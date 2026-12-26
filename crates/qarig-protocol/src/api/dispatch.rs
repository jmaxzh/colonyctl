use std::borrow::Cow;
use std::fmt;

use schemars::{JsonSchema, Schema, SchemaGenerator, json_schema};
use serde::{Deserialize, Deserializer, Serialize, Serializer, de};
use ts_rs::TS;

use super::views::{JobView, StepView, TaskView};
use crate::Sha256Digest;
use crate::domain::{
    CheckSpec, Dispatcher, Effort, JobFile, JobState, LocalCode, Requirements, WorkspaceSpec,
};
use crate::ids::{
    AgentName, AttemptNo, ClientRequestId, JobId, NodeName, ResourceName, SessionId, TaskId,
};
use crate::steps::StepKind;

/// The domain of [`DispatchRequest::idempotency_hash`].
pub const DISPATCH_HASH_DOMAIN: &str = "qarig dispatch v1";

/// `POST /api/v1/jobs`: dispatch a named agent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DispatchRequest {
    /// The agent definition to use.
    pub agent: AgentName,
    /// The prompt (at most 512 KiB).
    pub prompt: String,
    /// A short title for the board; defaults to the prompt's first line.
    #[serde(default)]
    pub title: Option<String>,
    /// The task to join; defaults to the dispatcher's session, or a new task.
    #[serde(default)]
    pub task: Option<TaskId>,
    /// A title for the task when this dispatch creates it.
    #[serde(default)]
    pub task_title: Option<String>,
    /// Who dispatches.
    pub dispatcher: Dispatcher,
    /// Idempotency key: a repeated dispatch with the same key and the same request
    /// ([`DispatchRequest::idempotency_hash`]) returns the first job; the same key with a
    /// different request is `409 conflict`. Keys are global: use a UUID.
    #[serde(default)]
    pub client_request_id: Option<ClientRequestId>,
    /// Where the job runs.
    #[serde(deserialize_with = "WorkspaceSpec::deserialize_strict")]
    pub workspace: WorkspaceSpec,
    /// Run the job on this node only; `None` lets the hub choose. While the node is offline,
    /// busy or draining the job waits for it.
    #[serde(default)]
    pub node: Option<NodeName>,
    /// Requirements added to the definition's (resources and labels are united;
    /// platforms must agree).
    #[serde(default)]
    pub requires: Requirements,
    /// Timeout in seconds; `None` uses the hub's default.
    #[serde(default)]
    pub timeout_s: Option<u64>,
    /// What the job has to find out, one by one (at most 200, ids unique). The agent reports
    /// each result with its evidence, and the job's verdict follows from them.
    #[serde(default)]
    pub checks: Vec<CheckSpec>,
    /// The model for this job, instead of the definition's. `None` and none in the definition:
    /// the newest one the runtime picks on the machine (see `RuntimeView.automaticModel`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// The reasoning effort for this job, instead of the definition's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<Effort>,
    /// The code to test instead of a `ref`: a working directory of the dispatching machine.
    /// Only for a `git_worktree` workspace without `ref`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local: Option<LocalCode>,
    /// Files and directories of the dispatching machine the agent gets, at most 32, each
    /// uploaded before (`PUT /api/v1/uploads/{sha256}`). Only for a `git_worktree` workspace.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub files: Vec<JobFile>,
}

impl DispatchRequest {
    /// The hash a repeated `clientRequestId` is compared by:
    /// `SHA-256("qarig dispatch v1" || 0x00 || canonical JSON of the request)` with
    /// [`crate::canonical_json`], computed over the request as received (no defaults
    /// filled in) without `dispatcher.turnId`, which changes from turn to turn when an
    /// orchestrator retries. `dispatcher.kind` and `dispatcher.sessionId` are kept, so
    /// another session that reuses a key gets a conflict instead of someone else's job. Of
    /// `local`, the bundle is left out.
    pub fn idempotency_hash(&self) -> Result<Sha256Digest, serde_json::Error> {
        let mut value = serde_json::to_value(self)?;
        if let Some(dispatcher) = value
            .get_mut("dispatcher")
            .and_then(serde_json::Value::as_object_mut)
        {
            dispatcher.remove("turnId");
        }
        forget_bundle(&mut value);
        Ok(Sha256Digest::of_json(DISPATCH_HASH_DOMAIN, &value))
    }
}

/// The domain of [`RunRequest::idempotency_hash`].
pub const RUN_HASH_DOMAIN: &str = "qarig run v1";

/// `POST /api/v1/commands`: run a command on a node, without an agent. The answer is a
/// [`DispatchResponse`]: the command is a job like any other, with the agent `command`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RunRequest {
    /// The program and its arguments. No shell reads them.
    pub command: Vec<String>,
    /// The node that runs it.
    pub node: NodeName,
    /// Where it runs.
    #[serde(deserialize_with = "WorkspaceSpec::deserialize_strict")]
    pub workspace: WorkspaceSpec,
    /// A short title for the board; defaults to the command.
    #[serde(default)]
    pub title: Option<String>,
    /// The task to join, as for a dispatch.
    #[serde(default)]
    pub task: Option<TaskId>,
    /// Exclusive resources it needs, for example `screen`.
    #[serde(default)]
    pub resources: Vec<ResourceName>,
    /// Timeout in seconds; `None` uses the hub's default.
    #[serde(default)]
    pub timeout_s: Option<u64>,
    /// Idempotency key, as for a dispatch.
    #[serde(default)]
    pub client_request_id: Option<ClientRequestId>,
    /// Who runs it.
    pub dispatcher: Dispatcher,
}

impl RunRequest {
    /// The hash a repeated `clientRequestId` is compared by, like a dispatch's.
    pub fn idempotency_hash(&self) -> Result<Sha256Digest, serde_json::Error> {
        let mut value = serde_json::to_value(self)?;
        if let Some(dispatcher) = value["dispatcher"].as_object_mut() {
            dispatcher.remove("turnId");
        }
        Ok(Sha256Digest::of_json(RUN_HASH_DOMAIN, &value))
    }
}

/// Leaves the bundle of `local` out of a request that is hashed: the commit says what the code
/// is, and git may pack the same commit differently at another time.
pub(super) fn forget_bundle(request: &mut serde_json::Value) {
    if let Some(local) = request
        .get_mut("local")
        .and_then(serde_json::Value::as_object_mut)
    {
        local.remove("bundle");
        local.remove("bundleSize");
    }
}

/// The answer to a dispatch (`201 Created`, or `200 OK` when deduplicated).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
pub struct DispatchResponse {
    /// The job.
    pub job: JobId,
    /// The task it joined.
    pub task: TaskId,
    /// Its state.
    pub state: JobState,
    /// Whether `clientRequestId` matched an earlier dispatch, so no new job was created.
    pub deduplicated: bool,
}

/// `POST /api/v1/jobs/{job}/stop` and `/cancel`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct StopRequest {
    /// Why, for the record.
    #[serde(default)]
    pub reason: Option<String>,
    /// Who asks, filled in by the CLI and the MCP server like the dispatcher of a dispatch
    /// (recorded as `<kind>:<session id>`). The board's requests are recorded as `board`.
    #[serde(default)]
    pub by: Option<Dispatcher>,
}

/// The answer to stop and cancel.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
pub struct JobActionResponse {
    /// The job after the request.
    pub job: JobView,
    /// Whether the request changed anything (`false` if the job had already finished or
    /// was already stopping).
    pub changed: bool,
}

/// Query of `GET /api/v1/jobs`, newest first.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
pub struct ListJobsQuery {
    /// Only jobs of this task.
    #[serde(default)]
    pub task: Option<TaskId>,
    /// Only jobs in this state.
    #[serde(default)]
    pub state: Option<JobState>,
    /// At most this many (default 50, at most 500).
    #[serde(default)]
    pub limit: Option<u32>,
    /// Only jobs with a smaller id (paging).
    #[serde(default)]
    pub before: Option<JobId>,
}

/// A page of jobs.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
pub struct JobList {
    /// The jobs, newest first.
    pub jobs: Vec<JobView>,
    /// Pass as `before` to get the next page; `None` on the last page.
    pub next_before: Option<JobId>,
}

/// Query of `GET /api/v1/jobs/{job}/steps`, in order.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
pub struct StepsQuery {
    /// The attempt; defaults to the latest.
    #[serde(default)]
    pub attempt: Option<AttemptNo>,
    /// Only steps with a higher `seq`.
    #[serde(default)]
    pub after_seq: Option<u64>,
    /// Only the last this many matching steps (still in order); `afterSeq` is then
    /// ignored.
    #[serde(default)]
    pub tail: Option<u32>,
    /// Only steps of these kinds, comma-separated (for example `message,error`).
    #[serde(default)]
    pub kinds: Option<StepKindList>,
    /// At most this many (default 200, at most 1000).
    #[serde(default)]
    pub limit: Option<u32>,
}

/// A list of step kinds, written comma-separated in query strings
/// (`kinds=message,error`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StepKindList(pub Vec<StepKind>);

impl fmt::Display for StepKindList {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (i, kind) in self.0.iter().enumerate() {
            if i > 0 {
                f.write_str(",")?;
            }
            f.write_str(kind.as_str())?;
        }
        Ok(())
    }
}

impl std::str::FromStr for StepKindList {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        s.split(',')
            .filter(|part| !part.is_empty())
            .map(|part| StepKind::parse(part).ok_or_else(|| format!("unknown step kind `{part}`")))
            .collect::<Result<Vec<_>, _>>()
            .map(Self)
    }
}

impl Serialize for StepKindList {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for StepKindList {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = Cow::<'de, str>::deserialize(deserializer)?;
        text.parse().map_err(de::Error::custom)
    }
}

impl JsonSchema for StepKindList {
    fn schema_name() -> Cow<'static, str> {
        "StepKindList".into()
    }

    fn json_schema(_: &mut SchemaGenerator) -> Schema {
        json_schema!({
            "description": "Step kinds, comma-separated (for example `message,error`).",
            "type": "string",
            "pattern": "^([a-z_]+)(,[a-z_]+)*$"
        })
    }
}

impl TS for StepKindList {
    type WithoutGenerics = Self;
    type OptionInnerType = Self;

    fn name(_: &ts_rs::Config) -> String {
        "string".to_owned()
    }

    fn inline(cfg: &ts_rs::Config) -> String {
        Self::name(cfg)
    }
}

/// Query of `GET /api/v1/tasks`, most recent activity first.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
pub struct ListTasksQuery {
    /// Only tasks created by this dispatching session (the board's `?s=` links).
    #[serde(default)]
    pub session: Option<SessionId>,
    /// The `nextBefore` of the previous page.
    #[serde(default)]
    pub before: Option<String>,
    /// At most this many (default 50, at most 500).
    #[serde(default)]
    pub limit: Option<u32>,
}

/// A page of tasks.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
pub struct TaskList {
    /// The tasks, most recent activity first.
    pub tasks: Vec<TaskView>,
    /// An opaque cursor: pass it as `before` to get the next page; `None` on the last
    /// page.
    pub next_before: Option<String>,
}

/// A page of steps.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
pub struct StepList {
    /// The steps, in order.
    pub steps: Vec<StepView>,
    /// Pass as `afterSeq` to get the next page; `None` when there are no more steps yet.
    pub next_after_seq: Option<u64>,
}
