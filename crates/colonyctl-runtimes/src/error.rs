use std::io;
use std::path::PathBuf;

use colonyctl_platform::PlatformError;
use colonyctl_protocol::domain::{Outcome, RuntimeId};
use colonyctl_protocol::node::RejectReason;

/// Errors from runtimes and the types around them.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum RuntimeError {
    /// No runtime is registered for the id.
    #[error("no runtime `{0}` is available on this node")]
    UnknownRuntime(RuntimeId),
    /// The runtime's CLI was not found.
    #[error("{runtime} is not installed")]
    NotInstalled {
        /// The runtime.
        runtime: RuntimeId,
    },
    /// The runtime's CLI is not logged in.
    #[error("{runtime} is not logged in")]
    NotLoggedIn {
        /// The runtime.
        runtime: RuntimeId,
    },
    /// The runtime is installed but cannot run this job where the node runs now (Codex's
    /// sandbox in Windows session 0); the node started differently, or another node, can.
    #[error("{runtime} cannot run this job on this node: {detail}")]
    Unavailable {
        /// The runtime.
        runtime: RuntimeId,
        /// Why, and what to change.
        detail: String,
    },
    /// The definition asks for something the runtime cannot honour. Refused, never
    /// approximated (ADR 0014).
    #[error("{runtime} cannot honour `{option}`: {detail}")]
    UnsupportedOption {
        /// The runtime.
        runtime: RuntimeId,
        /// The option, for example `effort`.
        option: String,
        /// Why.
        detail: String,
    },
    /// After start, the agent has MCP servers, apps or plugins active that are not part of
    /// the job (architecture §4); the job is not run.
    #[error("the agent loaded MCP servers that are not part of the job: {active:?}")]
    IsolationFailed {
        /// The unexpected servers.
        active: Vec<String>,
    },
    /// After start, the agent reports a permission mode other than the one the job asked
    /// for (Claude Code's `system/init`; managed settings can force a mode); the job is not
    /// run.
    #[error("the agent runs in permission mode `{reported}` instead of `{expected}`")]
    PermissionMode {
        /// The mode the job asked for.
        expected: String,
        /// The mode the agent reported (empty when it reported none).
        reported: String,
    },
    /// After start, the agent reports a sandbox wider than the job's permissions (for
    /// example a writable root outside the working directory, or network access, from
    /// the user's or a project's Codex configuration); the job is not run.
    #[error("the agent's sandbox is wider than the job's permissions: {0}")]
    SandboxWidened(String),
    /// The job would run with wider permissions than its definition grants, because of
    /// the agent's own configuration on this node (for example Claude Code settings that
    /// let a `workspace-write` job edit outside its workspace). Refused, never approximated
    /// (ADR 0023); `detail` names the configuration and how to fix it.
    #[error("{detail}")]
    PolicyDenied {
        /// What widens the job, and how to fix it.
        detail: String,
    },
    /// A launch plan is malformed (for example a file outside the job directory).
    #[error("invalid launch plan: {0}")]
    InvalidPlan(String),
    /// A `${node:NAME}` reference has no value in the node's secret source.
    #[error("secret `{0}` is not available on this node")]
    MissingSecret(String),
    /// A platform operation (spawning, ending a process tree) failed.
    #[error(transparent)]
    Platform(#[from] PlatformError),
    /// A file operation failed.
    #[error("{operation} {}: {source}", path.display())]
    Io {
        /// What was attempted.
        operation: &'static str,
        /// The path concerned.
        path: PathBuf,
        /// The underlying error.
        #[source]
        source: io::Error,
    },
    /// The agent's pipes failed.
    #[error("agent I/O failed: {0}")]
    AgentIo(#[source] io::Error),
    /// The agent sent something the runtime cannot work with (not a parse problem of a
    /// single line, which is recorded and skipped, but a broken exchange).
    #[error("agent protocol error: {0}")]
    Protocol(String),
    /// The agent answered a request with an error.
    #[error("the agent reported an error: {0}")]
    Agent(String),
    /// The agent did not answer in time.
    #[error("timed out waiting for {0}")]
    Timeout(&'static str),
    /// The agent process has exited; the session cannot be used any more.
    #[error("the agent session has ended")]
    SessionEnded,
    /// The node stopped receiving session events.
    #[error("the node stopped receiving session events")]
    NodeGone,
    /// The operation is not implemented yet (M1a scaffolding; names the operation).
    #[error("{0} is not implemented yet")]
    NotImplemented(&'static str),
}

impl RuntimeError {
    pub(crate) fn io(operation: &'static str, path: impl Into<PathBuf>, source: io::Error) -> Self {
        Self::Io {
            operation,
            path: path.into(),
            source,
        }
    }

    /// The `job_rejected` reason when this error happens while the attempt is being
    /// prepared (before `job_accepted`), or `None` when it is not a reason to reject.
    /// After `job_accepted` no error rejects: the attempt ends with
    /// [`RuntimeError::outcome`] (`exit.end = not_started` if the process never started).
    pub fn reject_reason(&self) -> Option<RejectReason> {
        match self {
            Self::UnknownRuntime(_) | Self::NotInstalled { .. } | Self::Unavailable { .. } => {
                Some(RejectReason::RuntimeUnavailable)
            }
            Self::NotLoggedIn { .. } => Some(RejectReason::RuntimeNotLoggedIn),
            Self::UnsupportedOption { .. } => Some(RejectReason::UnsupportedOption),
            Self::PolicyDenied { .. } => Some(RejectReason::PolicyDenied),
            Self::InvalidPlan(_) | Self::MissingSecret(_) => Some(RejectReason::InvalidRequest),
            _ => None,
        }
    }

    /// How an attempt ends when this error happens after the agent was launched.
    pub fn outcome(&self) -> Outcome {
        match self {
            Self::Protocol(_) | Self::Agent(_) | Self::SessionEnded => Outcome::AgentError,
            _ => Outcome::InfraError,
        }
    }
}
