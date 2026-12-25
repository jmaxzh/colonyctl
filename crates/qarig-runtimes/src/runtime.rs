//! The [`Runtime`] and [`AgentSession`] traits (architecture §8).

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use qarig_protocol::domain::RuntimeId;
use qarig_protocol::ids::{ArtifactName, AttemptNo, JobId, LeaseEpoch, SessionId};
use qarig_protocol::node::{ArtifactKind, RuntimeCapabilities};
use qarig_protocol::usage::{UsageRecord, UsageSource};
use serde::{Deserialize, Serialize};

use crate::RuntimeError;
use crate::approval::{AgentRequest, Decision};
use crate::fingerprint::FingerprintInput;
use crate::info::{QuotaSnapshot, RuntimeInfo};
use crate::io::{SessionExit, SessionIo};
use crate::job::{JobDir, JobSpec};
use crate::plan::LaunchPlan;
use crate::telemetry::TelemetryMapper;

/// An agent CLI plus the code that drives it: Codex, Claude Code, or an ACP agent.
///
/// The node uses a runtime in this order for each attempt:
///
/// 1. While preparing (before `job_accepted`), [`Runtime::prepare`] computes the
///    [`LaunchPlan`], the node writes the plan's files and `launch.json` and resolves its
///    secrets. Nothing is started yet; a failure here rejects the attempt
///    ([`RuntimeError::reject_reason`]).
/// 2. The node commits `launching(job, attempt, lease_epoch)` and `job_accepted` in one
///    transaction. From here on the attempt ends with `job_finished`, never with
///    `job_rejected`; a failure before the process starts ends it as `infra_error` with
///    `exit.end = not_started`.
/// 3. [`Runtime::start`] spawns the agent (as a [`qarig_platform::ProcessTree`], with
///    the attempt's marker in its environment), sends [`crate::SessionEvent::Spawned`]
///    right away, establishes the session and returns it.
/// 4. The node sends the prompt with [`AgentSession::send`] and consumes events until
///    the turn ends, then calls [`AgentSession::dispose`].
///
/// After a node restart, an attempt that had not ended is never started or resumed again:
/// the node ends its process tree and reports it `lost` (ADR 0015). The node may still
/// call [`Runtime::collect`] for it.
#[async_trait]
pub trait Runtime: Send + Sync {
    /// The runtime's id; may carry a parameter, for example `acp:gemini`.
    fn id(&self) -> RuntimeId;

    /// What the node can do with this runtime: run the definition's skills (the node
    /// unpacks them into [`JobDir::skill_dir`] before [`Runtime::prepare`]), receive the
    /// agent's telemetry, report a structured verdict. The node reports them in
    /// `node_info` (protocol 1.1), and the hub gives the node no job that needs one it
    /// lacks. The default is none of them.
    fn capabilities(&self) -> RuntimeCapabilities {
        RuntimeCapabilities::default()
    }

    /// Finds the CLI the user actually runs and reports its version, login state and
    /// billing mode. Never fails: problems are reported in the result.
    async fn detect(&self) -> RuntimeInfo;

    /// Reads the agent account's quota, if the runtime can (Codex:
    /// `account/rateLimits/read`).
    async fn quota(&self) -> Option<QuotaSnapshot>;

    /// Computes how to start the agent for `job` in `dir`. Refuses options the runtime
    /// cannot honour instead of approximating them.
    async fn prepare(&self, job: &JobSpec, dir: &JobDir) -> Result<LaunchPlan, RuntimeError>;

    /// Starts the agent from a plan whose secrets are resolved, and establishes the
    /// session. Verifies the agent's isolation where the runtime can (Codex: only the
    /// job's MCP servers are active) and fails with [`RuntimeError::IsolationFailed`]
    /// otherwise.
    async fn start(
        &self,
        plan: LaunchPlan,
        io: SessionIo,
    ) -> Result<Box<dyn AgentSession>, RuntimeError>;

    /// Files to upload for a session besides the raw archive, which the node uploads
    /// itself: for example the native transcript. Only files inside the runtime's own
    /// session directory (Codex `~/.codex/sessions`) that are not credential files
    /// (`~/.codex/auth.json`, `~/.claude/.credentials.json`) are returned; the node checks
    /// the resolved paths again before uploading.
    async fn collect(&self, session: &SessionRef) -> Result<Vec<Artifact>, RuntimeError>;

    /// Reads the per-request usage in a file [`Runtime::collect`] returned for `session`
    /// (Codex: the `token_usage_record` lines of the rollout file). `bytes` is the copy the
    /// node uploaded, with known secrets masked. The node calls this after the upload, also
    /// for attempts that ended before it ran a version that reads transcripts, and sends
    /// the records as `usage` events followed by one `usage_summary` per source. Pure: no
    /// I/O, so that `qarig reprocess` can call it on an uploaded artifact. A line it
    /// cannot read is counted in [`TranscriptUsage::unreadable`] and never fails anything.
    ///
    /// `None` (the default): the runtime reads no usage from this file, and the node
    /// reports no transcript source for it.
    fn transcript_usage(
        &self,
        _session: &SessionRef,
        _artifact: &Artifact,
        _bytes: &[u8],
    ) -> Option<TranscriptUsage> {
        None
    }

    /// How to read the agent's OpenTelemetry, if the runtime knows it: which attributes
    /// may leave the node, and which records are API requests or name the account
    /// ([`crate::telemetry`]). `None` (the default): the node still archives what the
    /// agent sends to the attempt's endpoint, but forwards no attributes and maps no usage.
    fn telemetry(&self) -> Option<Arc<dyn TelemetryMapper>> {
        None
    }

    /// The agent's configuration files and directories whose content goes into the
    /// attempt's environment fingerprint ([`crate::fingerprint`]), each with a label that
    /// does not contain the user's path and the format it is masked in (Codex:
    /// `CODEX_HOME/config.toml`, `AGENTS.md` and `skills/`; Claude Code:
    /// [`crate::fingerprint::claude_code_inputs`]). Never credential files. The node
    /// hashes them while the agent starts; a missing file is recorded as missing. The
    /// default is none.
    fn fingerprint_inputs(&self, job: &JobSpec) -> Vec<FingerprintInput> {
        let _ = job;
        Vec::new()
    }
}

/// A running agent session.
///
/// Dropping a session without [`AgentSession::dispose`] ends its process tree too (it
/// owns a [`qarig_platform::ProcessTree`]), but without the graceful exit that lets
/// the agent flush its telemetry.
#[async_trait]
pub trait AgentSession: Send {
    /// The agent's session id (Codex thread id, Claude Code session id, ACP session id).
    fn session_id(&self) -> &SessionId;

    /// What the node records to find the session again ([`Runtime::collect`], and a later
    /// job that goes on from it, [`JobSpec::fork`]).
    fn session_ref(&self) -> SessionRef;

    /// Starts a turn with `prompt` (passed through the agent's stdin protocol, never on
    /// the command line). Returns once the agent accepted the turn; the turn's progress
    /// and end arrive as events. The first turn also carries what the plan asks for
    /// (Codex: skill input items and the verdict's `outputSchema`).
    async fn send(&mut self, prompt: &str) -> Result<(), RuntimeError>;

    /// Gives the agent a message while its turn runs (Codex `turn/steer`; Claude Code: another
    /// user message on its input). `id` is the message's UUID. Never tried again by the
    /// runtime: the message must not arrive twice.
    async fn steer(&mut self, id: &str, text: &str) -> Result<Steered, RuntimeError> {
        let _ = (id, text);
        Err(RuntimeError::NotImplemented("AgentSession::steer"))
    }

    /// Asks the agent to end the current turn (Codex `turn/interrupt`, Claude Code's
    /// `interrupt` control request, ACP `session/cancel`). The turn's end arrives as an
    /// event; if it does not within the grace period, the node calls
    /// [`AgentSession::dispose`], which ends the process tree. Returns once the request
    /// is written, without waiting for the agent's answer, so the grace period is never
    /// held up by an agent that does not answer.
    async fn interrupt(&mut self) -> Result<(), RuntimeError>;

    /// Answers a request the agent made, from the definition and without waiting for a
    /// human. Runtimes answer every vendor request through the same logic (normally
    /// [`crate::ApprovalPolicy::decide`] from [`SessionIo::approvals`]) and record the
    /// answer as a step; this method exposes that decision.
    async fn on_request(&mut self, request: AgentRequest) -> Result<Decision, RuntimeError>;

    /// Ends the session: lets the agent exit gracefully (Codex: close stdin, which also
    /// flushes its final telemetry), waits up to `grace`, then ends the whole process
    /// tree. Returns once the tree is confirmed gone.
    async fn dispose(self: Box<Self>, grace: Duration) -> Result<SessionExit, RuntimeError>;
}

/// What became of a message given to an agent while its turn runs ([`AgentSession::steer`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Steered {
    /// The agent has it, in this turn.
    Delivered,
    /// Written to the agent; [`crate::SessionEvent::MessageRead`] follows when it has read it,
    /// in this turn or in one of its own right after.
    Written,
    /// No turn was running any more: the agent does not have it.
    TooLate,
}

/// Identifies a session on its node, so that its transcript can be collected (also after
/// the node restarted) and a later job can go on from it ([`JobSpec::fork`]). Stored
/// as `session.json` in the job directory.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionRef {
    /// The runtime.
    pub runtime: RuntimeId,
    /// The job.
    pub job: JobId,
    /// The attempt.
    pub attempt: AttemptNo,
    /// The attempt's lease epoch.
    pub lease_epoch: LeaseEpoch,
    /// The agent's session id.
    pub session_id: SessionId,
    /// The attempt's job directory.
    pub job_dir: PathBuf,
    /// The working directory.
    pub working_dir: PathBuf,
    /// The agent's native transcript (Codex: the rollout file from `thread/start`).
    pub transcript: Option<PathBuf>,
    /// The CLI version that ran the session.
    pub runtime_version: Option<String>,
}

impl SessionRef {
    /// The job directory.
    pub fn dir(&self) -> JobDir {
        JobDir::new(self.job_dir.clone())
    }
}

/// A file a runtime wants uploaded for a session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Artifact {
    /// What it is.
    pub kind: ArtifactKind,
    /// A name for people, for example `rollout.jsonl` (a single path component).
    pub name: ArtifactName,
    /// Where it is on the node.
    pub path: PathBuf,
    /// The media type, if known.
    pub media_type: Option<String>,
}

/// The per-request usage a runtime read from one file of a session
/// ([`Runtime::transcript_usage`]).
#[derive(Debug, Clone, PartialEq)]
pub struct TranscriptUsage {
    /// The source of every record (Codex: [`UsageSource::CodexRollout`]).
    pub source: UsageSource,
    /// One record per API request, in the file's order; a request id appears once.
    pub records: Vec<UsageRecord>,
    /// How many lines could not be read: not JSON, or a usage line without the fields a
    /// record needs. Lines of other kinds are skipped without being counted.
    pub unreadable: u64,
    /// What was wrong with the first unreadable line, for a notice.
    pub problem: Option<String>,
}

impl TranscriptUsage {
    /// Nothing read yet from a file of `source`.
    pub fn new(source: UsageSource) -> Self {
        Self {
            source,
            records: Vec::new(),
            unreadable: 0,
            problem: None,
        }
    }

    /// Counts an unreadable line; the first problem is kept.
    pub fn skip(&mut self, problem: impl FnOnce() -> String) {
        self.unreadable += 1;
        if self.problem.is_none() {
            self.problem = Some(problem());
        }
    }
}
