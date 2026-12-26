//! The HTTP API on `127.0.0.1:7600`, used by the CLI, the MCP server and the board
//! (architecture §10, §12; ADR 0014). Routes, authentication and errors are described in
//! `docs/api.md`.
//!
//! JSON field names are `camelCase` because the board consumes these types through
//! TypeScript bindings generated with `ts-rs` (`web/src/generated/`). Text produced by
//! agents sits under fields named `untrusted`.

mod board;
mod dispatch;
mod error;
mod files;
pub mod mcp;
mod message;
mod nodes;
mod proof;
mod report;
mod views;
mod wait;

pub use board::{
    BOARD_FINISHED_JOBS_PER_TASK, BOARD_TASK_DAYS, BoardCounts, BoardEvent, BoardLoginLink,
    BoardSnapshot, HubPause, StorageWarning, StorageWarningKind,
};
pub use dispatch::{
    DISPATCH_HASH_DOMAIN, DispatchRequest, DispatchResponse, JobActionResponse, JobList,
    ListJobsQuery, ListTasksQuery, RunRequest, StepKindList, StepList, StepsQuery, StopRequest,
    TaskList,
};
pub use error::{ApiError, EXIT_WAIT_TIMED_OUT, ErrorDetail, MissingRequirement, RequirementKind};
pub use files::{MAX_UPLOAD_CHUNK_BYTES, UNUSED_UPLOAD_HOURS, UploadQuery, UploadStatus};
pub use message::{ContinueRequest, ContinuesView, MessageView, QuestionView, SendMessageRequest};
pub use nodes::{
    AddNodeRequest, AddNodeResponse, ForgetNodeResponse, NodeActionRequest, NodeActionResponse,
};
pub use proof::{HEALTH_CHALLENGE_PARAM, HUB_PROOF_DOMAIN, HubChallenge, HubProof, hub_proof};
pub use report::{
    CheckCounts, CheckReview, CheckView, EvidenceState, EvidenceView, JobReport,
    ReviewCheckRequest, TaskReport,
};
pub use views::{
    AgentView, JobUntrusted, JobUsage, JobUsageSource, JobView, MAX_FINAL_MESSAGE_BYTES, NodeView,
    QuotaState, QuotaView, Rejection, ResourceView, RuntimeView, StepView, StopInfo, TaskCounts,
    TaskView, TunnelState, TunnelView, WaitReason, WaitingFor,
};
pub use wait::{
    AttentionKind, AttentionView, MAX_WAIT_TIMEOUT_S, WaitMode, WaitRequest, WaitRequestError,
    WaitResponse,
};

/// The default API port. The API listens on loopback only.
pub const DEFAULT_API_PORT: u16 = 7600;

/// Route paths (axum syntax for path parameters).
pub mod routes {
    /// `GET`: liveness, no authentication. With `?challenge=<64 hex>`
    /// ([`super::HubChallenge`]) the answer also carries the hub's proof
    /// ([`super::hub_proof`]), which clients check before they send the token.
    pub const HEALTH: &str = "/api/v1/health";
    /// `GET`: [`super::AgentView`] list.
    pub const AGENTS: &str = "/api/v1/agents";
    /// `GET`: [`super::NodeView`] list; `POST` (API token only): register a node
    /// ([`super::AddNodeRequest`], [`super::AddNodeResponse`]).
    pub const NODES: &str = "/api/v1/nodes";
    /// `POST` (API token only): give the node no new work ([`super::NodeActionResponse`]).
    pub const NODE_DRAIN: &str = "/api/v1/nodes/{name}/drain";
    /// `POST` (API token only): end `drain` ([`super::NodeActionResponse`]).
    pub const NODE_RESUME: &str = "/api/v1/nodes/{name}/resume";
    /// `POST` (API token only): revoke the node's token and give it no more jobs
    /// ([`super::ForgetNodeResponse`]).
    pub const NODE_FORGET: &str = "/api/v1/nodes/{name}/forget";
    /// `GET`: [`super::JobList`] ([`super::ListJobsQuery`]); `POST`: dispatch
    /// ([`super::DispatchRequest`]).
    pub const JOBS: &str = "/api/v1/jobs";
    /// `POST`: run a command ([`RunRequest`](super::RunRequest)).
    pub const COMMANDS: &str = "/api/v1/commands";
    /// `GET`: one [`super::JobView`].
    pub const JOB: &str = "/api/v1/jobs/{job}";
    /// `GET`: [`super::StepList`] ([`super::StepsQuery`]).
    pub const JOB_STEPS: &str = "/api/v1/jobs/{job}/steps";
    /// `GET`: [`super::JobReport`].
    pub const JOB_REPORT: &str = "/api/v1/jobs/{job}/report";
    /// `POST` (API token only): change the result of a check ([`super::ReviewCheckRequest`]);
    /// returns [`super::JobReport`].
    pub const CHECK_REVIEW: &str = "/api/v1/jobs/{job}/checks/{check}/review";
    /// `POST` (API token only): tell the agent something, or answer its question
    /// ([`super::SendMessageRequest`]); returns [`super::MessageView`].
    pub const JOB_MESSAGES: &str = "/api/v1/jobs/{job}/messages";
    /// `POST` (API token only): a new job that goes on where an ended one stopped
    /// ([`super::ContinueRequest`]); returns [`super::DispatchResponse`].
    pub const JOB_CONTINUE: &str = "/api/v1/jobs/{job}/continue";
    /// `GET`: a file shown as evidence, by its SHA-256.
    pub const FILE: &str = "/api/v1/files/{sha256}";
    /// `GET` (API token only): how much of a file the hub has ([`super::UploadStatus`]);
    /// `PUT` (API token only): append a chunk ([`super::UploadQuery`]), returns
    /// [`super::UploadStatus`].
    pub const UPLOAD: &str = "/api/v1/uploads/{sha256}";
    /// `POST`: stop a job ([`super::StopRequest`]).
    pub const JOB_STOP: &str = "/api/v1/jobs/{job}/stop";
    /// `POST`: cancel a queued job ([`super::StopRequest`]).
    pub const JOB_CANCEL: &str = "/api/v1/jobs/{job}/cancel";
    /// `GET`: [`super::TaskList`] ([`super::ListTasksQuery`]).
    pub const TASKS: &str = "/api/v1/tasks";
    /// `GET`: one [`super::TaskView`].
    pub const TASK: &str = "/api/v1/tasks/{task}";
    /// `GET`: [`super::TaskReport`].
    pub const TASK_REPORT: &str = "/api/v1/tasks/{task}/report";
    /// `POST`: long-poll for finished jobs ([`super::WaitRequest`]).
    pub const WAIT: &str = "/api/v1/wait";
    /// `GET`: [`super::BoardSnapshot`].
    pub const BOARD: &str = "/api/v1/board";
    /// `GET`: server-sent [`super::BoardEvent`]s.
    pub const EVENTS: &str = "/api/v1/events";
    /// `POST` (API token only): a new one-time board login link
    /// ([`super::BoardLoginLink`]).
    pub const BOARD_LOGIN_LINKS: &str = "/api/v1/board/login-links";
    /// `GET`: exchanges a one-time code for the board cookie, then redirects to `/`.
    pub const BOARD_LOGIN: &str = "/board/login";
}

/// The file in the hub's data directory holding the API token (readable only by the
/// user): 32 bytes from a CSPRNG as 64 hexadecimal characters, compared in constant
/// time. Every process of that user can read it, including agents running on the hub's
/// machine (`docs/api.md` §2).
pub const API_TOKEN_FILE_NAME: &str = "api-token";

/// The board's session cookie (`HttpOnly; SameSite=Strict; Path=/`).
pub const BOARD_COOKIE_NAME: &str = "qarig_board";

/// Set by the node in every agent process it starts, and forwarded to the job's MCP
/// servers. The CLI and `qarig mcp` refuse to dispatch when it is set. This prevents
/// accidental recursion; it is not a security boundary (an agent can unset it or call the
/// API directly).
pub const JOB_ENV_VAR: &str = "QARIG_JOB_ID";

/// The environment variable Claude Code sets for the commands it runs; identifies the
/// dispatching Claude Code session.
pub const CLAUDE_CODE_SESSION_ENV_VAR: &str = "CLAUDE_CODE_SESSION_ID";

/// The `_meta` key Codex attaches to every MCP tool call; its `thread_id` and `turn_id`
/// identify the dispatching Codex session and turn.
pub const CODEX_TURN_METADATA_KEY: &str = "x-codex-turn-metadata";
