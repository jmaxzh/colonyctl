use std::fmt;

use schemars::JsonSchema;
use serde::{Deserialize, Deserializer, Serialize, de};
use ts_rs::TS;

use crate::ids::{RepoName, SessionId, TaskId, TurnId};

/// How a job ended, decided by the hub (architecture §2, ADR 0015).
///
/// The node reports how the attempt ended in `job_finished`; the hub decides the job's
/// outcome from that report, its own deadlines and stop requests. A failed test is
/// `completed` with verdict `failed`; a crashed agent is `agent_error` with no verdict.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize, JsonSchema, TS,
)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum Outcome {
    /// The agent finished its turn normally.
    Completed,
    /// The agent or its CLI failed (crash, error result, refused request).
    AgentError,
    /// colonyctl or the machine failed (spawn error, workspace error, lost resource).
    InfraError,
    /// The agent's account ran out of quota.
    QuotaExhausted,
    /// The job exceeded its timeout and was ended.
    Timeout,
    /// The job was stopped or cancelled on request.
    Stopped,
    /// The attempt's end is unknown: the node crashed or stayed offline beyond the
    /// threshold. Nothing is retried automatically.
    Lost,
}

/// The agent's own judgement of the thing under test, reported in a structured way.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize, JsonSchema, TS,
)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    /// What was tested works.
    Passed,
    /// What was tested does not work.
    Failed,
    /// The agent could not test it (missing access, broken environment, unclear task).
    Blocked,
}

/// The structured report an agent returns when its definition sets
/// `verdict = "structured"`. This is also the shape of the JSON the agent is asked to
/// produce.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
pub struct VerdictReport {
    /// The verdict.
    pub verdict: Verdict,
    /// A short explanation written by the agent. Untrusted text. The node cuts it to
    /// [`crate::node::limits::MAX_EVENT_TEXT_BYTES`] before it leaves the node.
    #[serde(default)]
    pub summary: String,
}

// Architecture §7:
//
// queued -> assigned -> running -> finished
//    |         |  `- rejected -> queued
//    `---------`---- stop ----> stopping -> finished
//
// (A plain comment: the doc comment goes into the MCP tools' schemas, which models read.)
/// The scheduler state of a job. A job is `finished` exactly when it has an outcome; API
/// views carry the outcome in a separate field that is non-null exactly in this state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "snake_case")]
pub enum JobState {
    /// Waiting for a node.
    Queued,
    /// Sent to a node, not yet confirmed running.
    Assigned,
    /// The node reported the agent process started.
    Running,
    /// A stop was requested; waiting for the node to confirm the process tree is gone.
    Stopping,
    /// Ended; see the outcome.
    Finished,
}

impl JobState {
    /// Whether the job has ended.
    pub const fn is_finished(self) -> bool {
        matches!(self, Self::Finished)
    }
}

/// How the job's working directory is prepared on the node.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(
    tag = "kind",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
#[non_exhaustive]
pub enum WorkspaceSpec {
    /// Run in an existing directory on the node. Jobs sharing a directory are not
    /// isolated from each other.
    ///
    /// The node resolves the path (symbolic links, junctions, case) and refuses it with
    /// `policy_denied` unless it lies under one of the node's `workspace_roots` and does
    /// not overlap the node's data directory, colonyctl's configuration or a runtime's
    /// configuration and credentials (`~/.codex`, `~/.claude`).
    Directory {
        /// Absolute path on the node.
        path: String,
    },
    /// Create a git worktree of a registered repository under the node's `worktree_root`
    /// and run in it (protocol 1.2). The node fetches the repository first and checks the
    /// commit out detached, on no branch.
    GitWorktree {
        /// The repository's name in the node's `node.toml` (`[repos.<name>]`); never a
        /// path or a URL. Only nodes that report the repository get the job.
        repo: RepoName,
        /// The branch of the remote, tag or commit to check out; `None` takes the remote's
        /// default branch.
        #[serde(rename = "ref", default)]
        git_ref: Option<String>,
    },
    /// Run in the registered checkout of a repository itself, without a worktree
    /// (protocol 1.2). Jobs that do so are not isolated from each other or from the
    /// machine's owner, and nothing is fetched.
    Repository {
        /// The repository's name in the node's `node.toml` (`[repos.<name>]`).
        repo: RepoName,
    },
}

impl WorkspaceSpec {
    /// The registered repository the workspace needs, if it names one.
    pub fn repo(&self) -> Option<&RepoName> {
        match self {
            Self::Directory { .. } => None,
            Self::GitWorktree { repo, .. } | Self::Repository { repo } => Some(repo),
        }
    }

    /// The workspace for a job in the repository `repo`: a worktree of its own at `git_ref`,
    /// or the node's checkout itself with `no_worktree`. `None` when both are asked for: the
    /// checkout is used as it is.
    pub fn of_repo(repo: RepoName, git_ref: Option<String>, no_worktree: bool) -> Option<Self> {
        match (no_worktree, git_ref) {
            (false, git_ref) => Some(Self::GitWorktree { repo, git_ref }),
            (true, None) => Some(Self::Repository { repo }),
            (true, Some(_)) => None,
        }
    }

    /// Reads a workspace in a request, where an unknown field is an error: a misspelt `ref`
    /// must not run the job on the default branch. Frames read [`WorkspaceSpec`] itself,
    /// which ignores unknown fields (`docs/protocol.md` §1).
    pub(crate) fn deserialize_strict<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Self, D::Error> {
        let value = serde_json::Value::deserialize(deserializer)?;
        let given: Vec<String> = value
            .as_object()
            .map(|fields| fields.keys().cloned().collect())
            .unwrap_or_default();
        let spec: Self = serde_json::from_value(value).map_err(de::Error::custom)?;
        let known: &[&str] = match &spec {
            Self::Directory { .. } => &["kind", "path"],
            Self::GitWorktree { .. } => &["kind", "repo", "ref"],
            Self::Repository { .. } => &["kind", "repo"],
        };
        match given.iter().find(|key| !known.contains(&key.as_str())) {
            Some(unknown) => Err(de::Error::custom(format!(
                "unknown field `{unknown}` in `workspace`"
            ))),
            None => Ok(spec),
        }
    }
}

/// The kind of program that dispatched a job.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "kebab-case")]
#[non_exhaustive]
pub enum DispatcherKind {
    /// A Claude Code session (through the CLI or the MCP server).
    ClaudeCode,
    /// A Codex session (through the MCP server).
    Codex,
    /// The `colonyctl` CLI used outside a known agent session (for example by a person).
    Cli,
    /// Anything else.
    Other,
}

impl fmt::Display for DispatcherKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::ClaudeCode => "claude-code",
            Self::Codex => "codex",
            Self::Cli => "cli",
            Self::Other => "other",
        })
    }
}

/// Who dispatched a job. See `docs/api.md` for how the CLI and the MCP server determine
/// it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
pub struct Dispatcher {
    /// The kind of dispatching program.
    pub kind: DispatcherKind,
    /// The dispatching agent session, if known.
    pub session_id: Option<SessionId>,
    /// The turn inside that session, if known.
    pub turn_id: Option<TurnId>,
}

impl Dispatcher {
    /// The task a dispatch without an explicit task joins: `<kind>:<session id>`, or `None`
    /// when the session is unknown (the hub then creates a new task for the job).
    pub fn default_task_id(&self) -> Option<TaskId> {
        self.session_id
            .as_ref()
            .map(|session| TaskId::new(format!("{}:{session}", self.kind)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_task_from_session() {
        let dispatcher = Dispatcher {
            kind: DispatcherKind::ClaudeCode,
            session_id: Some(SessionId::new("8f2c")),
            turn_id: None,
        };
        assert_eq!(
            dispatcher.default_task_id(),
            Some(TaskId::new("claude-code:8f2c"))
        );
    }
}
