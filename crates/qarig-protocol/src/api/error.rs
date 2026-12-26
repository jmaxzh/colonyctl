use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use ts_rs::TS;

use crate::ids::{AgentName, JobId, NodeName, TaskId};

/// The body of every API error response:
/// `{"code": "...", "message": "...", ...details}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
pub struct ApiError {
    /// A message for people.
    pub message: String,
    /// The machine-readable code and its details.
    #[serde(flatten)]
    pub detail: ErrorDetail,
}

impl ApiError {
    /// Creates an error.
    pub fn new(detail: ErrorDetail, message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            detail,
        }
    }

    /// The HTTP status code for this error.
    pub fn http_status(&self) -> u16 {
        self.detail.http_status()
    }
}

/// Machine-readable error codes, tagged by `code`. Clients treat codes they do not know
/// as `other` and rely on the HTTP status and message.
///
/// The same body is what `qarig` prints on stderr when a command fails and what an
/// MCP tool returns as its error result; [`ErrorDetail::cli_exit_code`] gives the CLI's
/// exit code. `dispatch_inside_job`, `hub_unreachable` and `hub_unverified` are produced
/// by the CLI and the MCP server themselves, never by the hub.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(
    tag = "code",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
#[non_exhaustive]
pub enum ErrorDetail {
    /// The request is malformed (HTTP 400).
    InvalidRequest {
        /// The offending field, if one can be named.
        field: Option<String>,
    },
    /// Missing or invalid token or cookie (HTTP 401).
    Unauthorized,
    /// Not allowed, for example a bad `Host` or `Origin`, or the board's cookie used to
    /// dispatch (HTTP 403).
    Forbidden,
    /// Something does not exist (HTTP 404).
    NotFound {
        /// What kind of thing: `job`, `task`, `agent`, `node`.
        entity: String,
        /// Its id.
        id: String,
    },
    /// The request conflicts with the current state, for example a `clientRequestId`
    /// reused with a different body, or cancelling a job that already runs (HTTP 409).
    Conflict {
        /// The job concerned, if any.
        job: Option<JobId>,
    },
    /// The agent name is not defined (HTTP 404).
    UnknownAgent {
        /// The requested name.
        agent: AgentName,
        /// The defined names.
        known: Vec<AgentName>,
    },
    /// No node can ever satisfy the requirements (HTTP 422). Fails at dispatch instead of
    /// queueing forever.
    UnsatisfiableRequirements {
        /// What is missing, with the nodes that do have it.
        missing: Vec<MissingRequirement>,
    },
    /// The task already has the most unfinished jobs allowed (HTTP 429).
    TaskJobLimit {
        /// The task.
        task: TaskId,
        /// The limit.
        limit: u32,
    },
    /// The hub already has the most unfinished jobs allowed in total (HTTP 429,
    /// `[hub] max_unfinished_jobs`).
    JobLimit {
        /// The limit.
        limit: u32,
    },
    /// The body exceeds a limit (HTTP 413).
    PayloadTooLarge {
        /// The limit in bytes.
        limit: u64,
    },
    /// The hub is starting or shutting down (HTTP 503).
    Unavailable,
    /// Refused by the CLI or the MCP server: the caller runs inside a job
    /// (`QARIG_JOB_ID` is set). This guards against accidental recursion only; it is
    /// not a security boundary.
    DispatchInsideJob,
    /// The CLI or the MCP server could not reach the hub's API.
    HubUnreachable,
    /// The CLI or the MCP server did not send the API token: what answers on the API port
    /// could not prove that it is the hub of this data directory (the health endpoint's
    /// answer to a challenge, [`super::hub_proof`]).
    HubUnverified,
    /// An unexpected error (HTTP 500).
    Internal,
    /// A code this version does not know.
    #[serde(other)]
    Other,
}

impl ErrorDetail {
    /// The HTTP status code for this error.
    pub fn http_status(&self) -> u16 {
        match self {
            Self::InvalidRequest { .. } => 400,
            Self::Unauthorized => 401,
            Self::Forbidden | Self::DispatchInsideJob => 403,
            Self::NotFound { .. } | Self::UnknownAgent { .. } => 404,
            Self::Conflict { .. } => 409,
            Self::PayloadTooLarge { .. } => 413,
            Self::UnsatisfiableRequirements { .. } => 422,
            Self::TaskJobLimit { .. } | Self::JobLimit { .. } => 429,
            Self::Unavailable | Self::HubUnreachable | Self::HubUnverified => 503,
            Self::Internal | Self::Other => 500,
        }
    }

    /// The exit code of a failed `qarig` command (`docs/api.md` §8). `0` is success;
    /// `qarig wait` exits with [`EXIT_WAIT_TIMED_OUT`] when it timed out with jobs
    /// still pending.
    pub fn cli_exit_code(&self) -> u8 {
        match self {
            Self::Internal | Self::Other => 1,
            Self::InvalidRequest { .. } | Self::PayloadTooLarge { .. } => 2,
            Self::NotFound { .. } | Self::UnknownAgent { .. } => 3,
            Self::Conflict { .. } => 4,
            Self::UnsatisfiableRequirements { .. } => 5,
            Self::TaskJobLimit { .. } | Self::JobLimit { .. } => 6,
            Self::Unauthorized | Self::Forbidden | Self::DispatchInsideJob => 7,
            Self::Unavailable | Self::HubUnreachable | Self::HubUnverified => 8,
        }
    }
}

/// The exit code of `qarig wait` when it timed out while jobs were still pending.
pub const EXIT_WAIT_TIMED_OUT: u8 = 9;

/// One requirement no node satisfies.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
pub struct MissingRequirement {
    /// What kind of requirement.
    pub requirement: RequirementKind,
    /// The required value, for example `phone` or `macos`.
    pub value: String,
    /// Nodes that do have it (but fail another requirement). Empty if none.
    pub nodes_with_it: Vec<NodeName>,
}

/// A kind of requirement. Clients read a kind they do not know (one a later hub
/// produces) as [`RequirementKind::Other`] and rely on the value and the message.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum RequirementKind {
    /// The agent's runtime (installed and allowed).
    Runtime,
    /// A resource.
    Resource,
    /// A platform.
    Platform,
    /// A label.
    Label,
    /// The definition's permission level (above every node's maximum).
    Permissions,
    /// The definition's MCP servers (not on any node's allow-list).
    McpCommand,
    /// The workspace (no node allows the directory in its `workspace_roots`).
    Workspace,
    /// The definition's skills (no node runs skills for its runtime; protocol 1.1).
    Skills,
    /// The URL of one of the definition's MCP servers (not under any node's `mcp_urls`).
    McpUrl,
    /// A `${node:NAME}` secret one of the definition's MCP servers refers to (not in any
    /// node's `mcp_secrets`).
    McpSecret,
    /// The node the dispatch names (`node`).
    Node,
    /// The registered repository the workspace names (`[repos.<name>]` of the nodes).
    Repo,
    /// The definition's `user_plugins` (no node has `[policy] allow_user_plugins`).
    UserPlugins,
    /// Checks reported one by one (`checks`; no node runs a version that does).
    Checks,
    /// Continuing an earlier job (its node runs a version that cannot).
    Continue,
    /// Code or files of the dispatching machine (no node runs a version that takes them).
    Files,
    /// The model or effort the dispatch asks for (`model`, `effort`; no node's list has it).
    Model,
    /// Running a command without an agent (the node's owner does not allow it, or the node runs a
    /// version that cannot).
    Commands,
    /// A kind this version does not know. Read only; the hub never produces it.
    #[serde(other)]
    Other,
}
