//! Parameters of the MCP tools served by `qarig mcp` (stdio, architecture §12).
//!
//! Tool parameters use `snake_case` names, as written in the architecture document,
//! because they are read by language models rather than by the board. Results are the
//! API's JSON types. A failed call returns a tool result with `isError: true` whose text
//! is an [`super::ApiError`] (`docs/api.md` §7). The MCP server never accepts inline
//! agent definitions and refuses to dispatch when [`super::JOB_ENV_VAR`] is set
//! (`dispatch_inside_job`).

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::dispatch::{
    DispatchRequest, ListJobsQuery, RunRequest, StepKindList, StepsQuery, StopRequest,
};
use super::message::{ContinueRequest, SendMessageRequest};
use super::report::ReviewCheckRequest;
use super::wait::{WaitMode, WaitRequest};
use crate::domain::{
    CheckSpec, CheckStatus, Dispatcher, Effort, JobState, Requirements, WorkspaceSpec,
};
use crate::ids::{
    AgentName, AttemptNo, CheckId, ClientRequestId, JobId, NodeName, RepoName, ResourceName, TaskId,
};
use crate::steps::StepKind;

/// The number of steps `get_job_steps` returns when `limit` is not given.
pub const DEFAULT_STEPS_LIMIT: u32 = 20;

/// The longest text per field of a step returned by `get_job_steps`; longer text is cut
/// and the step marked `truncated`. Keeps tool results small enough for a model's
/// context.
pub const MAX_STEP_TEXT_BYTES: usize = 4 * 1024;

/// How many jobs `list_jobs` returns when the caller gives no `limit`.
pub const DEFAULT_LIST_JOBS_LIMIT: u32 = 20;

/// How much of each job's agent-written text (`untrusted`) `list_jobs` returns; `get_job`
/// has it whole.
pub const MAX_LISTED_TEXT_BYTES: usize = 1024;

/// Tool names.
pub mod tools {
    /// List agent definitions. No parameters; returns `AgentView[]`.
    pub const LIST_AGENTS: &str = "list_agents";
    /// List nodes. No parameters; returns `NodeView[]`.
    pub const LIST_NODES: &str = "list_nodes";
    /// List jobs ([`super::ListJobsParams`]); returns `JobList`.
    pub const LIST_JOBS: &str = "list_jobs";
    /// Get one job ([`super::JobParams`]); returns `JobView`.
    pub const GET_JOB: &str = "get_job";
    /// Get a job's steps ([`super::GetJobStepsParams`]); returns `StepList`.
    pub const GET_JOB_STEPS: &str = "get_job_steps";
    /// Dispatch a named agent ([`super::DispatchJobParams`]); returns `DispatchResponse`.
    pub const DISPATCH_JOB: &str = "dispatch_job";
    /// Run a command without an agent ([`super::RunCommandParams`]); returns the `JobView`.
    pub const RUN_COMMAND: &str = "run_command";
    /// Wait for jobs ([`super::WaitJobsParams`]); returns `WaitResponse`.
    pub const WAIT_JOBS: &str = "wait_jobs";
    /// Stop a job ([`super::StopJobParams`]); returns `JobActionResponse`.
    pub const STOP_JOB: &str = "stop_job";
    /// Cancel a queued job ([`super::StopJobParams`]); returns `JobActionResponse`.
    pub const CANCEL_JOB: &str = "cancel_job";
    /// Get the results of a job's or a task's checks ([`super::GetReportParams`]); returns
    /// `JobReport` or `TaskReport`, with the evidence's local paths.
    pub const GET_REPORT: &str = "get_report";
    /// Change the result of a check ([`super::ReviewCheckParams`]); returns `JobReport`.
    pub const REVIEW_CHECK: &str = "review_check";
    /// Tell a running job's agent something or answer its question
    /// ([`super::SendMessageParams`]); returns `MessageView`.
    pub const SEND_MESSAGE: &str = "send_message";
    /// Go on where an ended job stopped ([`super::ContinueJobParams`]); returns
    /// `DispatchResponse`.
    pub const CONTINUE_JOB: &str = "continue_job";
}

/// Parameters of `list_jobs`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ListJobsParams {
    /// Only jobs of this task.
    #[serde(default)]
    pub task: Option<TaskId>,
    /// Only jobs in this state.
    #[serde(default)]
    pub state: Option<JobState>,
    /// At most this many (default 20).
    #[serde(default)]
    pub limit: Option<u32>,
    /// Only jobs with a smaller id (paging).
    #[serde(default)]
    pub before: Option<JobId>,
}

impl From<ListJobsParams> for ListJobsQuery {
    fn from(p: ListJobsParams) -> Self {
        Self {
            task: p.task,
            state: p.state,
            limit: Some(p.limit.unwrap_or(DEFAULT_LIST_JOBS_LIMIT)),
            before: p.before,
        }
    }
}

/// Parameters of `get_job`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct JobParams {
    /// The job id (the number without `#`).
    pub job: JobId,
}

/// Parameters of `get_job_steps`. Text fields of the returned steps are cut to
/// [`MAX_STEP_TEXT_BYTES`]. The job's final message is also in `get_job`
/// (`untrusted.finalMessage`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct GetJobStepsParams {
    /// The job id.
    pub job: JobId,
    /// The attempt; defaults to the latest.
    #[serde(default)]
    pub attempt: Option<AttemptNo>,
    /// Only steps after this sequence number.
    #[serde(default)]
    pub after_seq: Option<u64>,
    /// Only the last this many steps (for example `tail: 5` for how the job ended), at
    /// most 1000.
    #[serde(default)]
    pub tail: Option<u32>,
    /// Only steps of these kinds, for example `["message", "error"]`.
    #[serde(default)]
    pub kinds: Vec<StepKind>,
    /// At most this many (default 20, or `tail` when it is given).
    #[serde(default)]
    pub limit: Option<u32>,
}

/// The most steps `get_job_steps` asks for at once (the API's limit).
pub const MAX_STEPS_LIMIT: u32 = 1000;

impl From<&GetJobStepsParams> for StepsQuery {
    fn from(p: &GetJobStepsParams) -> Self {
        Self {
            attempt: p.attempt,
            after_seq: p.after_seq,
            tail: p.tail,
            kinds: (!p.kinds.is_empty()).then(|| StepKindList(p.kinds.clone())),
            // A tail without a limit is the whole tail, not the default page of it.
            limit: Some(p.limit.unwrap_or_else(|| {
                p.tail
                    .map_or(DEFAULT_STEPS_LIMIT, |tail| tail.min(MAX_STEPS_LIMIT))
            })),
        }
    }
}

/// Parameters of `dispatch_job`. Only named agents; unsatisfiable requirements fail
/// immediately.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DispatchJobParams {
    /// The agent name (see `list_agents`).
    pub agent: AgentName,
    /// The prompt.
    pub prompt: String,
    /// A short title for the board.
    #[serde(default)]
    pub title: Option<String>,
    /// The task to join; defaults to the calling session when it can be identified. A
    /// result whose task ends in `:job-<id>` means the session was not identified: pass
    /// that task explicitly in later dispatches to keep the jobs together.
    #[serde(default)]
    pub task: Option<TaskId>,
    /// A title for the task if this call creates it.
    #[serde(default)]
    pub task_title: Option<String>,
    /// An idempotency key, best a UUID; retrying with the same key and the same
    /// parameters returns the same job, also from a later turn.
    #[serde(default)]
    pub client_request_id: Option<ClientRequestId>,
    /// The working directory on the node: `{"kind": "directory", "path": "..."}`. It must
    /// lie under one of the node's allowed workspace roots. Give either this or `repo`.
    #[serde(default, deserialize_with = "optional_workspace")]
    pub workspace: Option<WorkspaceSpec>,
    /// Instead of `workspace`: a git repository registered on the nodes, by name (never a
    /// path or a URL). The job runs in a new worktree of its own.
    #[serde(default)]
    pub repo: Option<RepoName>,
    /// With `repo`: the branch of the remote, tag or commit to check out (default: the
    /// remote's default branch).
    #[serde(rename = "ref", default)]
    pub git_ref: Option<String>,
    /// With `repo`: run in the node's own checkout as it is, without a worktree. Only for
    /// jobs that change no code.
    #[serde(default)]
    pub no_worktree: bool,
    /// Run the job on this node only (see `list_nodes`); it waits while the node is offline,
    /// busy, draining or out of quota. Leave it out to let the hub choose.
    #[serde(default)]
    pub node: Option<NodeName>,
    /// Extra requirements, for example `{"resources": ["phone"]}`.
    #[serde(default)]
    pub requires: Requirements,
    /// Timeout in seconds.
    #[serde(default)]
    pub timeout_s: Option<u64>,
    /// What the job has to find out, one by one, for example `[{"id": "A1", "title":
    /// "Close the tab and open it again: still signed in"}]`. The agent reports each result
    /// with screenshots or other files, and the job's verdict follows from them. Read them
    /// with `get_report`. Do not repeat them in the prompt.
    #[serde(default)]
    pub checks: Vec<CheckSpec>,
    /// The model for this job. Leave it out: the newest suitable one is taken. Only for a reason
    /// you can name; `list_nodes` has the models of each machine.
    #[serde(default)]
    pub model: Option<String>,
    /// How hard the agent thinks, for example `low` when the steps are clear and the results easy
    /// to tell, `medium` for most tests, `high` when it has to find out why something fails.
    #[serde(default)]
    pub effort: Option<Effort>,
    /// Test the code of this directory of the machine you run on (an absolute path) as it is
    /// now, with commits that are not pushed and changes that are not committed; ignored files
    /// stay out. With `repo`, instead of `ref`. Nothing in the directory changes.
    #[serde(default)]
    pub local: Option<String>,
    /// Files and directories of the machine you run on that the agent needs, as absolute
    /// paths: an installer, test scripts. The agent is told where they are. Do not send
    /// secrets it does not need. With `repo`, not with
    /// `no_worktree`.
    #[serde(default)]
    pub files: Vec<String>,
}

impl DispatchJobParams {
    /// The API request, with the dispatcher identified by the MCP server; an error says
    /// which of `workspace`, `repo`, `ref`, `local`, `files` and `no_worktree` do not go
    /// together. The server adds `local` and `files` once it has uploaded them.
    pub fn into_request(self, dispatcher: Dispatcher) -> Result<DispatchRequest, &'static str> {
        let sent = self.local.is_some() || !self.files.is_empty();
        if sent && (self.repo.is_none() || self.no_worktree) {
            return Err("local and files need repo, without no_worktree");
        }
        if self.local.is_some() && self.git_ref.is_some() {
            return Err("give either ref or local");
        }
        let workspace = match (self.workspace, self.repo) {
            (Some(_), Some(_)) | (None, None) => return Err("give either workspace or repo"),
            (Some(workspace), None) => {
                if self.git_ref.is_some() || self.no_worktree {
                    return Err("ref and no_worktree need repo");
                }
                workspace
            }
            (None, Some(repo)) => WorkspaceSpec::of_repo(repo, self.git_ref, self.no_worktree)
                .ok_or("ref cannot be given with no_worktree: the checkout is used as it is")?,
        };
        Ok(DispatchRequest {
            agent: self.agent,
            prompt: self.prompt,
            title: self.title,
            task: self.task,
            task_title: self.task_title,
            dispatcher,
            client_request_id: self.client_request_id,
            workspace,
            node: self.node,
            requires: self.requires,
            timeout_s: self.timeout_s,
            checks: self.checks,
            model: self.model,
            effort: self.effort,
            local: None,
            files: Vec::new(),
        })
    }
}

/// Parameters of `run_command`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RunCommandParams {
    /// The node that runs it (see `list_nodes`: `commands` says whether it does).
    pub node: NodeName,
    /// The program and its arguments, for example `["git", "log", "-1"]`. No shell reads them;
    /// for pipes, variables or several commands name one: `["pwsh", "-NoProfile", "-Command",
    /// "..."]`, `["bash", "-c", "..."]`.
    pub command: Vec<String>,
    /// Where it runs, as for `dispatch_job`: this or `repo`.
    #[serde(default, deserialize_with = "optional_workspace")]
    pub workspace: Option<WorkspaceSpec>,
    /// A git repository registered on the node. The command runs in the node's own checkout as it
    /// is, or with `ref` in a new worktree.
    #[serde(default)]
    pub repo: Option<RepoName>,
    /// With `repo`: the branch, tag or commit to check out in a new worktree.
    #[serde(rename = "ref", default)]
    pub git_ref: Option<String>,
    /// Exclusive resources it needs, for example `["screen"]` for a screenshot.
    #[serde(default)]
    pub resources: Vec<ResourceName>,
    /// When to end it, in seconds.
    #[serde(default)]
    pub timeout_s: Option<u64>,
    /// How long this call waits for the end, in seconds (default 60, at most 280). A command
    /// that takes longer goes on: wait for it with `wait_jobs`.
    #[serde(default)]
    pub wait_s: Option<u32>,
    /// A short title for the board.
    #[serde(default)]
    pub title: Option<String>,
    /// The task to join, as for `dispatch_job`.
    #[serde(default)]
    pub task: Option<TaskId>,
    /// Idempotency key for a retried call: use a UUID.
    #[serde(default)]
    pub client_request_id: Option<ClientRequestId>,
}

/// How long `run_command` waits when it is not told.
pub const DEFAULT_RUN_WAIT_S: u32 = 60;

impl RunCommandParams {
    /// The API request; an error says what does not go together.
    pub fn into_request(self, dispatcher: Dispatcher) -> Result<RunRequest, &'static str> {
        let workspace = match (self.workspace, self.repo) {
            (Some(_), Some(_)) | (None, None) => return Err("give either workspace or repo"),
            (Some(_), None) if self.git_ref.is_some() => return Err("ref needs repo"),
            (Some(workspace), None) => workspace,
            (None, Some(repo)) => {
                let own = self.git_ref.is_none();
                WorkspaceSpec::of_repo(repo, self.git_ref, own).ok_or("ref cannot be used here")?
            }
        };
        Ok(RunRequest {
            command: self.command,
            node: self.node,
            workspace,
            title: self.title,
            task: self.task,
            resources: self.resources,
            timeout_s: self.timeout_s,
            client_request_id: self.client_request_id,
            dispatcher,
        })
    }
}

/// [`WorkspaceSpec::deserialize_strict`] for a field that may be missing or `null`.
fn optional_workspace<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<WorkspaceSpec>, D::Error> {
    Option::<serde_json::Value>::deserialize(deserializer)?
        .map(WorkspaceSpec::deserialize_strict)
        .transpose()
        .map_err(serde::de::Error::custom)
}

/// Parameters of `wait_jobs`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WaitJobsParams {
    /// The jobs to wait for; or give `task`. To keep waiting, pass the previous result's
    /// `pending` here.
    #[serde(default)]
    pub jobs: Vec<JobId>,
    /// Wait for the jobs of this task that are unfinished now. First call only: jobs that
    /// finish between calls would be missed by a second call with `task`.
    #[serde(default)]
    pub task: Option<TaskId>,
    /// `any` (default) or `all`.
    #[serde(default)]
    pub mode: WaitMode,
    /// The previous result's `attentionCursor`; leave it out in the first call. The call also
    /// returns when a job needs you (`attention`): its agent asks something (answer with
    /// `send_message`), it seems stuck, or its machine went away.
    #[serde(default)]
    pub cursor: Option<u64>,
    /// At most 280 seconds; call again with `jobs` = the result's `pending` while jobs are
    /// pending.
    #[schemars(range(min = 1, max = 280))]
    pub timeout_s: u32,
}

impl From<WaitJobsParams> for WaitRequest {
    fn from(p: WaitJobsParams) -> Self {
        Self {
            jobs: p.jobs,
            task: p.task,
            mode: p.mode,
            attention: Some(p.cursor.unwrap_or(0)),
            timeout_s: p.timeout_s,
        }
    }
}

/// Parameters of `stop_job` and `cancel_job`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct StopJobParams {
    /// The job id.
    pub job: JobId,
    /// Why, for the record.
    #[serde(default)]
    pub reason: Option<String>,
}

impl StopJobParams {
    /// The API request, with the caller identified by the MCP server like a dispatcher.
    pub fn into_request(self, by: Dispatcher) -> StopRequest {
        StopRequest {
            reason: self.reason,
            by: Some(by),
        }
    }
}

/// Parameters of `get_report`. Give `job` or `task`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct GetReportParams {
    /// The job.
    #[serde(default)]
    pub job: Option<JobId>,
    /// Every job of this task that has checks: all rounds and machines.
    #[serde(default)]
    pub task: Option<TaskId>,
    /// Whether to fetch the evidence to this machine (default true). Each file then has a
    /// `localPath` you can open.
    #[serde(default = "yes")]
    pub files: bool,
    /// Only checks that did not pass (default false).
    #[serde(default)]
    pub not_passed: bool,
}

fn yes() -> bool {
    true
}

/// Parameters of `review_check`: change a result after you found out that the agent was
/// wrong, for example because its script or the environment failed. The agent's own result
/// stays recorded.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ReviewCheckParams {
    /// The job.
    pub job: JobId,
    /// The check.
    pub check: CheckId,
    /// The result it should have.
    pub status: CheckStatus,
    /// What you found out.
    pub reason: String,
}

impl ReviewCheckParams {
    /// The API request, with the caller identified by the MCP server like a dispatcher.
    pub fn into_request(self, by: Dispatcher) -> ReviewCheckRequest {
        ReviewCheckRequest {
            status: self.status,
            reason: self.reason,
            by: Some(by),
        }
    }
}

/// Parameters of `send_message`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SendMessageParams {
    /// The job.
    pub job: JobId,
    /// What to tell the agent. It reads it after the step it is doing.
    pub text: String,
    /// To answer its question: the number in `question` of the job or of `wait_jobs`.
    #[serde(default)]
    pub question: Option<u32>,
    /// Idempotency key for a retried call: use a UUID.
    #[serde(default)]
    pub client_request_id: Option<ClientRequestId>,
}

impl SendMessageParams {
    /// The API request, with the caller identified by the MCP server like a dispatcher.
    pub fn into_request(self, by: Dispatcher) -> SendMessageRequest {
        SendMessageRequest {
            text: self.text,
            question: self.question,
            client_request_id: self.client_request_id,
            by: Some(by),
        }
    }
}

/// Parameters of `continue_job`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ContinueJobParams {
    /// The ended job. The new job runs on its machine and in its directory, and its agent
    /// remembers it.
    pub job: JobId,
    /// What to do now, for example what was fixed.
    pub prompt: String,
    /// Check out this branch, tag or commit first (jobs with a worktree of their own only).
    #[serde(default, rename = "ref")]
    pub git_ref: Option<String>,
    /// Take over only the checks that have not passed (default false: all of them again).
    #[serde(default)]
    pub only_unfinished: bool,
    /// Start a new agent session, told only how the earlier job ended (default false).
    #[serde(default)]
    pub new_session: bool,
    /// Another agent; only with `new_session`.
    #[serde(default)]
    pub agent: Option<AgentName>,
    /// Another model; only with `new_session`.
    #[serde(default)]
    pub model: Option<String>,
    /// Another effort than the earlier job's, as for `dispatch_job`.
    #[serde(default)]
    pub effort: Option<Effort>,
    /// A short title; defaults to the earlier job's.
    #[serde(default)]
    pub title: Option<String>,
    /// Timeout in seconds; defaults to the earlier job's.
    #[serde(default)]
    pub timeout_s: Option<u64>,
    /// Idempotency key for a retried call: use a UUID.
    #[serde(default)]
    pub client_request_id: Option<ClientRequestId>,
    /// Check out the code of this directory of the machine you run on (an absolute path) as
    /// it is now, with commits that are not pushed and changes that are not committed; ignored
    /// files stay out. Instead of `ref`, and like it only for jobs with a worktree of their
    /// own. Nothing in the directory changes.
    #[serde(default)]
    pub local: Option<String>,
    /// Files and directories of the machine you run on that the agent needs, as absolute
    /// paths. One with the name of an earlier one replaces it.
    #[serde(default)]
    pub files: Vec<String>,
}

impl ContinueJobParams {
    /// The API request, with the caller identified by the MCP server like a dispatcher. The
    /// server adds `local` and `files` once it has uploaded them.
    pub fn into_request(self, dispatcher: Dispatcher) -> ContinueRequest {
        ContinueRequest {
            prompt: self.prompt,
            git_ref: self.git_ref,
            only_unfinished: self.only_unfinished,
            new_session: self.new_session,
            agent: self.agent,
            model: self.model,
            effort: self.effort,
            title: self.title,
            timeout_s: self.timeout_s,
            client_request_id: self.client_request_id,
            dispatcher,
            local: None,
            files: Vec::new(),
        }
    }
}
