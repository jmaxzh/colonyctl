//! Attempt execution, at most once per attempt (`docs/protocol.md` §7.3, ADR 0015).
//!
//! `start_job` puts an attempt in phase `preparing`: the node checks its policy, the
//! runtime, the workspace and the resources, creates the job directory, fetches and
//! unpacks the skill bundles into it, lets the runtime compute the launch plan and
//! resolves `${node:NAME}` secrets from `secrets.toml`.
//! Nothing runs yet; a failure answers `job_rejected` and a `stop_job` ends the attempt
//! as `stopped` with `exit.end = not_started`. Then `launching` is committed together
//! with `job_accepted`, and from there on the attempt ends with `job_finished` only. The
//! agent's events are pumped into the outbox (masked and limited), and `job_finished`
//! is committed with the end of the launch record once the process tree is gone.
//!
//! Unless `[node] telemetry = false`, preparing also opens the attempt's telemetry
//! endpoint ([`crate::otlp`]), which the runtime points the agent at; it is closed 10
//! seconds after the attempt ended, and `collect {otel}` uploads its archive after that.
//!
//! `collect {transcript}` uploads the files the runtime returns (Codex: the rollout) and
//! sends the usage the runtime reads from them as `usage` events and a `usage_summary`
//! per source, also for attempts that ended before this version ran.
//!
//! For a job with checks, preparing opens the attempt's URL of the report service
//! ([`crate::report`]). The agent has to have asked it for its tools before it works: a job
//! whose results cannot arrive ends as `infra_error`, not as "nothing tested". When the agent
//! completes its turn with checks unreported, it is asked for them once; that turn only adds
//! results. The verdict then follows from the results. Evidence is uploaded while the job runs.
//!
//! While the agent starts, the node gathers the environment fingerprint's parts
//! ([`crate::fprint`]); when the session reports itself (`SessionEvent::SessionInfo`) it
//! sends `session_info` with them, and tells the telemetry endpoint the session id once
//! `job_started` is queued. `job_started.quotaStart` and `job_finished.quotaEnd` carry the
//! latest quota snapshots the node holds for the runtime.
//!
//! For a `git_worktree` workspace preparing also creates the worktree ([`crate::worktree`]).
//! What an attempt that never started left, its worktree included, is removed once its end
//! is reported, outside the preparation, which a stop drops wherever it is.
//!
//! After a crash, attempts found in `launching`, `running` or `stopping` are never run
//! again: their recorded process tree is ended and they are reported `lost`.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use qarig_platform::{PlatformError, RecordedLaunch, RecordedTree};
use qarig_protocol::domain::{
    AgentDefSnapshot, CheckOutcome, MessageState, Outcome, Permissions, RuntimeId,
    SnapshotMcpServer, VerdictReport, WorkspaceSpec, verdict_report_of,
};
use qarig_protocol::ids::{
    ArtifactName, AttemptNo, JobId, LeaseEpoch, MessageId, ResourceName, SessionId,
};
use qarig_protocol::node::auth::AccountHmac;
use qarig_protocol::node::blob::BlobRef;
use qarig_protocol::node::limits::MAX_PATH_BYTES;
use qarig_protocol::node::{
    ArtifactEvent, ArtifactKind, AttemptPhase, Collect, CollectItem, ContinueFrom, ExitInfo,
    JobAccepted, JobFinished, JobKey, JobMessage, JobRejected, JobStarted, KnownEvent,
    MessageResultEvent, NodeEvent, NoticeEvent, NoticeLevel, ProcessEnd, ProcessIdentity,
    QuestionAnsweredEvent, RateLimitEvent, RejectReason, RunningAttempt, SessionInfoEvent,
    StartJob, StepEvent, StopJob, StopReason, TurnEndedEvent, TurnStatus as WireTurnStatus,
    UsageEvent, UsageSummaryEvent, UsageTotalsEvent,
};
use qarig_protocol::steps::{StepPayload, lifecycle, truncate_text};
use qarig_protocol::usage::{BillingMode as WireBillingMode, RateLimitSnapshot};
use qarig_protocol::{Sha256Digest, Timestamp};
use qarig_runtimes::io::{VerdictOutcome, limit_event_text, limit_raw_usage};
use qarig_runtimes::{
    AgentSession, ApprovalPolicy, BillingMode, EventSink, Fork, JobDir, JobSpec, LaunchPlan,
    LoginState, RawArchive, RawHeader, Runtime, RuntimeError, SessionDetails, SessionEvent,
    SessionIo, SessionRef, Steered, TranscriptUsage, TurnStatus,
};
use rusqlite::params;
use serde_json::{Map, Value};
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;
use tokio::time::Instant;

use crate::blob::{UploadOwner, digest_file};
use crate::bundle;
use crate::cleanup;
use crate::context::Context;
use crate::fprint;
use crate::otlp::{self, Registration, SessionLink};
use crate::policy::{self, Rejection};
use crate::report;
use crate::secrets::{FileSecrets, SECRETS_FILE_NAME};
use crate::store::{LaunchRow, NewEvent, epoch_i64, now_ms};
use crate::worktree;

mod collect;
mod prepare;
mod recover;

use prepare::{PrepareEnd, Prepared};

/// How long an agent may take to exit after its session is closed, before its tree is
/// ended.
const DISPOSE_GRACE: Duration = Duration::from_secs(10);

/// How long an agent gets after an interrupt when the stop names no grace period (the
/// node's own timeout).
const DEFAULT_STOP_GRACE: Duration = Duration::from_secs(10);

/// How long the node waits for a session's last events after it was disposed.
const PUMP_DRAIN_TIMEOUT: Duration = Duration::from_secs(10);

/// Capacity of a session's event channel.
const SESSION_EVENT_CAPACITY: usize = 256;

/// How long an agent may take to ask the report service for its tools, before the prompt is
/// sent. Claude Code's documentation does not say whether it connects before the first
/// prompt, so it gets [`REPORTS_CONNECT_LATE`] after the prompt as well.
const REPORTS_CONNECT: Duration = Duration::from_secs(30);

/// See [`REPORTS_CONNECT`].
const REPORTS_CONNECT_LATE: Duration = Duration::from_secs(90);

/// How long Claude Code gets to ask for the tools before the prompt is sent anyway.
const CLAUDE_CONNECT_FIRST: Duration = Duration::from_secs(5);

/// Why a job with checks ends when the agent never asked for the tools.
const NO_REPORTS: &str =
    "the agent did not connect to the node's report service, so results could not be reported";

/// How long an agent may take to be given a message.
const STEER_TIMEOUT: Duration = Duration::from_secs(20);

/// How long the node waits after a turn for the agent to begin another for a message it has not
/// read yet.
const UNREAD_GRACE: Duration = Duration::from_secs(60);

/// The parser version of the steps the node itself makes for messages.
const MESSAGE_PARSER: &str = "qarig-messages/1";

/// How long the turn may take in which the agent reports what it left out.
const REMINDER_TIMEOUT: Duration = Duration::from_secs(5 * 60);

/// How long the node waits for the fingerprint's parts when the session reports itself.
const FINGERPRINT_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct StopRequest {
    reason: StopReason,
    grace: Duration,
}

/// Which attempt: its job, number and lease epoch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct AttemptIds {
    pub job: JobId,
    pub attempt: AttemptNo,
    pub epoch: LeaseEpoch,
}

#[derive(Debug)]
struct Attempt {
    ids: AttemptIds,
    /// Whether it is a command, not an agent.
    command: bool,
    /// Its job's key, reported with it.
    job_key: Option<JobKey>,
    phase: AttemptPhase,
    process: Option<ProcessIdentity>,
    session_id: Option<SessionId>,
    stop: watch::Sender<Option<StopRequest>>,
    resources: Vec<ResourceName>,
    /// Where the agent works or will work, once that is decided.
    working_dir: Option<PathBuf>,
    finished_seq: Option<u64>,
    pending_collect: Vec<Collect>,
    /// Messages for the agent, once it runs.
    messages: mpsc::UnboundedSender<JobMessage>,
}

impl Attempt {
    fn is_active(&self) -> bool {
        self.phase != AttemptPhase::Ended
    }

    fn stop_requested(&self) -> bool {
        self.stop.borrow().is_some()
    }
}

/// Runs attempts and keeps their state.
#[derive(Debug)]
pub(crate) struct Executor {
    ctx: Arc<Context>,
    attempts: Mutex<BTreeMap<u64, Attempt>>,
    /// No new attempts: the program is about to stop. Changed and, before an attempt is
    /// taken, read under the lock of `attempts`.
    closed: AtomicBool,
    tasks: Mutex<Vec<JoinHandle<()>>>,
    /// Lease epochs whose `collect` is being carried out, with the items asked for
    /// meanwhile (the hub asks again on every new connection until the artifact arrives):
    /// they follow afterwards, rather than uploading the same file twice at once.
    collecting: Mutex<HashMap<u64, Vec<CollectItem>>>,
    /// Notices about collecting files sent during this run, by lease epoch.
    noticed: Mutex<HashSet<(u64, String)>>,
    /// Ended attempts whose process tree could not be ended (`treeGone: false`), by lease
    /// epoch: their resources stay busy until the remaining processes are gone.
    lingering: Mutex<BTreeMap<u64, Lingering>>,
    /// Lease epochs whose rejection the hub has not acknowledged, with its sequence number once
    /// it is committed. The hub may send the `start_job` again until it knows: that must not
    /// start what it is about to hear was rejected.
    rejecting: Mutex<BTreeMap<u64, Option<u64>>>,
    /// Held while evidence is uploaded.
    uploading_evidence: tokio::sync::Mutex<()>,
}

/// An ended attempt whose process tree may still run.
#[derive(Debug, Clone)]
struct Lingering {
    job: JobId,
    resources: Vec<ResourceName>,
    recorded: RecordedLaunch,
}

/// While it exists, the files of an attempt are not collected again and its job directory
/// is not removed.
#[derive(Debug)]
pub(crate) struct Collecting<'a> {
    executor: &'a Executor,
    epoch: u64,
    /// Whether it is over already, and the attempt perhaps collected by another.
    over: bool,
}

impl Collecting<'_> {
    /// Takes the items asked for meanwhile. Without any the collecting is over: whoever
    /// asks from then on collects them.
    fn asked_meanwhile(&mut self) -> Vec<CollectItem> {
        let mut collecting = self.executor.collecting();
        let items = collecting
            .get_mut(&self.epoch)
            .map(std::mem::take)
            .unwrap_or_default();
        if items.is_empty() {
            collecting.remove(&self.epoch);
            self.over = true;
        }
        items
    }
}

impl Drop for Collecting<'_> {
    fn drop(&mut self) {
        if !self.over {
            self.executor.collecting().remove(&self.epoch);
        }
    }
}

/// What the driver learns from the session's events.
enum Signal {
    TurnEnded {
        status: TurnStatus,
        error: Option<String>,
    },
    Exited(ExitInfo),
    /// The agent read a message written to it.
    MessageRead(String),
    /// The agent started another turn by itself, for a message.
    TurnResumed,
}

/// An agent that waits for the answer to its question.
#[derive(Debug, Clone, Copy)]
struct Waiting {
    question: u32,
    since: Instant,
}

/// What is needed to give a running agent something.
struct Talk<'a> {
    ids: AttemptIds,
    session: &'a mut dyn AgentSession,
    /// Where the steps the node makes itself go.
    steps: &'a EventSink,
    stop: &'a mut watch::Receiver<Option<StopRequest>>,
}

/// What the event pump collected.
#[derive(Default)]
struct PumpResult {
    verdict: Option<VerdictReport>,
}

/// How an attempt ended, before it is written as `job_finished`.
struct End {
    outcome: Outcome,
    verdict: Option<VerdictReport>,
    exit: Option<ExitInfo>,
    stop_requested: bool,
    duration_ms: Option<u64>,
    error: Option<String>,
    tree_gone: bool,
    /// The quota the node held for the runtime's account when the attempt ended.
    quota_end: Option<Vec<RateLimitSnapshot>>,
    /// Where the job's checks stand.
    checks: Vec<CheckOutcome>,
}

impl End {
    fn not_started(outcome: Outcome, stop_requested: bool, error: Option<String>) -> Self {
        Self {
            outcome,
            verdict: None,
            exit: Some(ExitInfo {
                code: None,
                signal: None,
                end: ProcessEnd::NotStarted,
            }),
            stop_requested,
            duration_ms: None,
            error,
            tree_gone: true,
            quota_end: None,
            checks: Vec::new(),
        }
    }
}

/// What the event pump of an attempt needs besides the session's events.
struct PumpSetup {
    ids: AttemptIds,
    runtime: RuntimeId,
    working_dir: PathBuf,
    model: Option<String>,
    /// The commit checked out for a `git_worktree` workspace.
    commit: Option<String>,
    /// The fingerprint's parts that do not depend on the agent, being gathered.
    fingerprint: JoinHandle<Map<String, Value>>,
    /// Tells the attempt's telemetry endpoint the session id.
    telemetry: Option<SessionLink>,
    /// Set for the turn in which the agent only adds results: its message and verdict do not
    /// replace those of the turn before.
    only_results: Arc<AtomicBool>,
}

/// The fingerprint's parts that do not depend on the agent: being gathered, or gathered
/// (`None` when that failed or took too long).
enum FingerprintBase {
    Pending(JoinHandle<Map<String, Value>>),
    Ready(Option<Map<String, Value>>),
}

impl FingerprintBase {
    async fn get(&mut self) -> Option<&Map<String, Value>> {
        if let Self::Pending(handle) = self {
            let parts = match tokio::time::timeout(FINGERPRINT_TIMEOUT, &mut *handle).await {
                Ok(Ok(parts)) => Some(parts),
                Ok(Err(e)) => {
                    tracing::warn!(error = %e, "gathering the environment fingerprint failed");
                    None
                }
                Err(_) => {
                    handle.abort();
                    tracing::warn!("gathering the environment fingerprint took too long");
                    None
                }
            };
            *self = Self::Ready(parts);
        }
        match self {
            Self::Ready(parts) => parts.as_ref(),
            Self::Pending(_) => None,
        }
    }
}

/// The protocol's billing mode of a runtime's; `None` when unknown.
fn wire_billing(billing: BillingMode) -> Option<WireBillingMode> {
    match billing {
        BillingMode::Subscription => Some(WireBillingMode::Subscription),
        BillingMode::Api => Some(WireBillingMode::Api),
        _ => None,
    }
}

fn wire_name<T: serde::Serialize>(value: &T) -> Option<String> {
    serde_json::to_value(value)
        .ok()
        .and_then(|v| v.as_str().map(str::to_owned))
}

/// A `message_result` event.
fn message_event(
    ids: AttemptIds,
    message: MessageId,
    state: MessageState,
    detail: Option<&str>,
) -> NewEvent {
    KnownEvent::MessageResult(MessageResultEvent {
        job: ids.job,
        attempt: ids.attempt,
        lease_epoch: ids.epoch,
        message,
        state,
        detail: detail.map(str::to_owned),
    })
    .into()
}

/// Waits until a stop is requested (never returns if the sender is gone without one).
async fn stop_requested(stop: &mut watch::Receiver<Option<StopRequest>>) -> StopRequest {
    loop {
        if let Some(request) = *stop.borrow_and_update() {
            return request;
        }
        if stop.changed().await.is_err() {
            std::future::pending::<()>().await;
        }
    }
}

/// Returns once the agent has asked the report service for its tools; never without one.
async fn wait_connected(reports: Option<&report::Registration>) {
    match reports {
        Some(reports) => reports.connected().await,
        None => std::future::pending().await,
    }
}

async fn sleep_until_opt(deadline: Option<Instant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(deadline).await,
        None => std::future::pending().await,
    }
}

fn wire_turn_status(status: TurnStatus) -> WireTurnStatus {
    match status {
        TurnStatus::Completed => WireTurnStatus::Completed,
        TurnStatus::Interrupted => WireTurnStatus::Interrupted,
        TurnStatus::QuotaExhausted => WireTurnStatus::QuotaExhausted,
        _ => WireTurnStatus::Failed,
    }
}

impl Executor {
    pub fn new(ctx: Arc<Context>) -> Arc<Self> {
        Arc::new(Self {
            ctx,
            attempts: Mutex::new(BTreeMap::new()),
            closed: AtomicBool::new(false),
            tasks: Mutex::new(Vec::new()),
            collecting: Mutex::new(HashMap::new()),
            noticed: Mutex::new(HashSet::new()),
            lingering: Mutex::new(BTreeMap::new()),
            rejecting: Mutex::new(BTreeMap::new()),
            uploading_evidence: tokio::sync::Mutex::new(()),
        })
    }

    fn lingering(&self) -> MutexGuard<'_, BTreeMap<u64, Lingering>> {
        self.lingering
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn rejecting(&self) -> MutexGuard<'_, BTreeMap<u64, Option<u64>>> {
        self.rejecting
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Forgets lingering trees that are gone now; called with every heartbeat and probe.
    pub fn check_lingering(&self) {
        let boot = self.ctx.store.boot_id().as_str().to_owned();
        let entries: Vec<(u64, RecordedLaunch)> = self
            .lingering()
            .iter()
            .map(|(epoch, l)| (*epoch, l.recorded.clone()))
            .collect();
        for (epoch, recorded) in entries {
            // An error reading the process table keeps the resources busy.
            if matches!(
                qarig_platform::recorded_tree_alive(&recorded, &boot),
                Ok(false)
            ) {
                tracing::info!(
                    epoch,
                    "the remaining processes of an ended attempt are gone"
                );
                self.lingering().remove(&epoch);
            }
        }
    }

    /// The job whose ended attempt still has processes running on `resource`, if any.
    pub fn lingering_holder_of(&self, resource: &ResourceName) -> Option<JobId> {
        self.lingering()
            .values()
            .find(|l| l.resources.contains(resource))
            .map(|l| l.job)
    }

    fn attempts(&self) -> MutexGuard<'_, BTreeMap<u64, Attempt>> {
        self.attempts.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Takes no new attempts from now on, provided that none is being prepared or runs;
    /// otherwise changes nothing and returns how many are. In one step: no attempt comes in
    /// between.
    pub fn close_if_idle(&self) -> Result<(), usize> {
        let attempts = self.attempts();
        match attempts.values().filter(|a| a.is_active()).count() {
            0 => {
                self.closed.store(true, Ordering::Relaxed);
                Ok(())
            }
            active => Err(active),
        }
    }

    /// Whether [`Executor::close_if_idle`] closed it.
    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Relaxed)
    }

    /// Whether the attempt with this lease epoch is being prepared or runs.
    pub fn is_active(&self, epoch: LeaseEpoch) -> bool {
        self.attempts()
            .get(&epoch.get())
            .is_some_and(Attempt::is_active)
    }

    /// Whether an attempt that is being prepared or runs works in `dir`, below it or above
    /// it.
    pub fn uses(&self, dir: &std::path::Path) -> bool {
        self.attempts().values().any(|attempt| {
            attempt.is_active()
                && attempt
                    .working_dir
                    .as_ref()
                    .is_some_and(|used| qarig_platform::paths::overlaps(used, dir))
        })
    }

    fn collecting(&self) -> std::sync::MutexGuard<'_, HashMap<u64, Vec<CollectItem>>> {
        self.collecting
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Keeps others from collecting the attempt's files. `None` while someone does, who
    /// then goes on with `items`.
    pub fn begin_collect(
        &self,
        epoch: LeaseEpoch,
        items: &[CollectItem],
    ) -> Option<Collecting<'_>> {
        let mut collecting = self.collecting();
        if let Some(asked) = collecting.get_mut(&epoch.get()) {
            for item in items {
                if !asked.contains(item) {
                    asked.push(*item);
                }
            }
            return None;
        }
        collecting.insert(epoch.get(), Vec::new());
        Some(Collecting {
            executor: self,
            epoch: epoch.get(),
            over: false,
        })
    }

    /// Removes what preparing left of an attempt that was never accepted or whose agent
    /// never started; everything else stays.
    async fn discard_unstarted(&self, epoch: LeaseEpoch) {
        worktree::discard_unused(&self.ctx, epoch).await;
        cleanup::discard_job_dir(&self.ctx, self, epoch).await;
    }

    pub(crate) fn spawn(&self, task: impl Future<Output = ()> + Send + 'static) {
        let mut tasks = self.tasks.lock().unwrap_or_else(PoisonError::into_inner);
        tasks.retain(|t| !t.is_finished());
        tasks.push(tokio::spawn(task));
    }

    /// Ends every attempt task abruptly. Dropping a session ends its process tree; the
    /// attempts' launch records stay open and are reported `lost` on the next start.
    pub fn shutdown(&self) {
        for task in self
            .tasks
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .drain(..)
        {
            task.abort();
        }
    }

    /// Waits for every attempt task to end (tests).
    #[cfg(test)]
    pub async fn idle(&self) {
        loop {
            let pending: Vec<_> = self
                .tasks
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .drain(..)
                .collect();
            if pending.is_empty() {
                return;
            }
            for task in pending {
                let _ = task.await;
            }
        }
    }

    /// Commits events directly (outside the batch writer), after what is queued. A
    /// transient failure (a full disk, an I/O error) is retried until the commit
    /// succeeds: these are lifecycle events, which are never dropped.
    /// Returns the last event's sequence number, or `None` if they could not be committed.
    async fn commit_now(&self, events: Vec<NewEvent>) -> Option<u64> {
        self.ctx.events.flush().await;
        let mut failures = 0u32;
        loop {
            match self.ctx.store.append(events.clone()) {
                Ok(seqs) => return seqs.last().map(|seq| seq.get()),
                Err(e) if e.is_transient() => {
                    tracing::error!(error = %e, failures, "cannot commit events; retrying");
                    tokio::time::sleep(crate::db::retry_delay(failures)).await;
                    failures = failures.saturating_add(1);
                }
                Err(e) => {
                    tracing::error!(error = %e, "cannot commit events");
                    return None;
                }
            }
        }
    }

    /// [`Self::commit_now`] for the connection's loop, which never waits for the disk: while
    /// it does, no heartbeat leaves, and no acknowledgement (which makes room) or stop is read.
    fn commit_later(self: &Arc<Self>, event: NewEvent) {
        let this = Arc::clone(self);
        self.spawn(async move {
            this.commit_now(vec![event]).await;
        });
    }

    /// Rejects an attempt; from now on its `start_job` is ignored.
    async fn reject(&self, ids: AttemptIds, rejection: &Rejection) {
        let epoch = ids.epoch.get();
        self.rejecting().insert(epoch, None);
        let committed = self.commit_now(vec![self.rejected(ids, rejection)]).await;
        match committed {
            Some(seq) => self.rejecting().insert(epoch, Some(seq)),
            None => self.rejecting().remove(&epoch),
        };
    }

    /// [`Self::reject`], as [`Self::commit_later`] does. If the node ends before that is
    /// committed, the hub sends the `start_job` again.
    fn reject_later(self: &Arc<Self>, ids: AttemptIds, rejection: Rejection) {
        self.rejecting().insert(ids.epoch.get(), None);
        let this = Arc::clone(self);
        self.spawn(async move { this.reject(ids, &rejection).await });
    }

    /// A notice, about an attempt if it names one.
    pub fn notice(
        &self,
        level: NoticeLevel,
        code: &str,
        message: &str,
        ids: Option<AttemptIds>,
    ) -> NewEvent {
        let (message, truncated) = limit_event_text(message, self.ctx.redactor());
        KnownEvent::Notice(NoticeEvent {
            level,
            code: code.to_owned(),
            message,
            job: ids.map(|i| i.job),
            attempt: ids.map(|i| i.attempt),
            lease_epoch: ids.map(|i| i.epoch),
            truncated,
        })
        .into()
    }

    fn rejected(&self, ids: AttemptIds, rejection: &Rejection) -> NewEvent {
        let (detail, truncated) = limit_event_text(&rejection.detail, self.ctx.redactor());
        KnownEvent::JobRejected(JobRejected {
            job: ids.job,
            attempt: ids.attempt,
            lease_epoch: ids.epoch,
            reason: self.ctx.events.reason_for_hub(rejection.reason),
            detail: Some(detail),
            truncated,
        })
        .into()
    }

    /// Handles a `start_job` frame, given as received so that the snapshot's hash is
    /// checked on the JSON the hub sent.
    pub fn start_job(self: &Arc<Self>, raw: &Value) {
        let ids = (|| {
            Some(AttemptIds {
                job: JobId::new(raw.get("job")?.as_u64()?),
                attempt: AttemptNo::new(u32::try_from(raw.get("attempt")?.as_u64()?).ok()?),
                epoch: LeaseEpoch::new(raw.get("leaseEpoch")?.as_u64()?),
            })
        })();
        let Some(ids) = ids else {
            let notice = self.notice(
                NoticeLevel::Warning,
                "invalid_command",
                "a start_job without job, attempt and lease epoch was ignored",
                None,
            );
            self.commit_later(notice);
            return;
        };
        let agent = raw.get("agent").cloned().unwrap_or(Value::Null);
        if AgentDefSnapshot::verify_received(&agent).is_err() {
            let rejection = Rejection::new(
                RejectReason::InvalidRequest,
                "the definition snapshot's hash does not match its content",
            );
            self.reject_unless_known(ids, rejection);
            return;
        }
        match serde_json::from_value::<StartJob>(raw.clone()) {
            Ok(command) => self.handle_start(command),
            Err(e) => {
                let rejection = Rejection::new(
                    RejectReason::InvalidRequest,
                    format!("invalid start_job: {e}"),
                );
                self.reject_unless_known(ids, rejection);
            }
        }
    }

    /// Rejects an attempt the node has not seen yet (a known one is never rejected: it
    /// is being prepared, runs, or has ended).
    fn reject_unless_known(self: &Arc<Self>, ids: AttemptIds, rejection: Rejection) {
        let known = self.rejecting().contains_key(&ids.epoch.get())
            || self.attempts().contains_key(&ids.epoch.get())
            || matches!(self.ctx.store.launch(ids.epoch), Ok(Some(_)));
        if !known {
            self.reject_later(ids, rejection);
        }
    }

    fn handle_start(self: &Arc<Self>, command: StartJob) {
        let ids = AttemptIds {
            job: command.job,
            attempt: command.attempt,
            epoch: command.lease_epoch,
        };
        // A repeated start_job changes nothing: ignored while preparing or running, the
        // job_finished sent again once ended.
        if self
            .attempts()
            .get(&ids.epoch.get())
            .is_some_and(Attempt::is_active)
        {
            tracing::debug!(job = %ids.job, epoch = ids.epoch.get(), "repeated start_job ignored");
            return;
        }
        if self.rejecting().contains_key(&ids.epoch.get()) {
            return;
        }
        match self.ctx.store.launch(ids.epoch) {
            Ok(Some(row)) => {
                let other_job = row
                    .job_key
                    .zip(command.job_key)
                    .is_some_and(|(known, sent)| known != sent);
                if row.job != ids.job.get() || row.attempt != ids.attempt.get() || other_job {
                    let notice = self.notice(
                        NoticeLevel::Warning,
                        "epoch_reused",
                        "a start_job names a lease epoch this node knows for another attempt",
                        Some(ids),
                    );
                    self.commit_later(notice);
                } else if row.state == "ended" || row.state == "lost" {
                    let this = Arc::clone(self);
                    self.spawn(async move { this.resend_finished(&row).await });
                }
                return;
            }
            Ok(None) => {}
            Err(e) => {
                tracing::error!(error = %e, "cannot read launch records");
                return;
            }
        }
        let known_higher = self
            .ctx
            .store
            .highest_epoch_of_job(ids.job)
            .ok()
            .flatten()
            .is_some_and(|epoch| epoch > ids.epoch.get())
            || self
                .attempts()
                .values()
                .any(|a| a.ids.job == ids.job && a.ids.epoch > ids.epoch);
        if known_higher {
            let rejection = Rejection::new(
                RejectReason::StaleEpoch,
                "this node knows a higher lease epoch for the job",
            );
            self.reject_later(ids, rejection);
            return;
        }
        if let Err(e) = self.ctx.store.note_start_job(ids.job, ids.epoch) {
            tracing::error!(error = %e, "cannot record the start_job");
        }
        let is_command = command.agent.definition.runtime == RuntimeId::Command;
        if let Some(rejection) = self.admission(is_command) {
            self.reject_later(ids, rejection);
            return;
        }
        let (stop, stop_rx) = watch::channel(None);
        let (messages, messages_rx) = mpsc::unbounded_channel();
        let attempt = Attempt {
            ids,
            command: is_command,
            job_key: command.job_key,
            phase: AttemptPhase::Preparing,
            process: None,
            session_id: None,
            stop,
            resources: command.resources.clone(),
            working_dir: None,
            finished_seq: None,
            pending_collect: Vec::new(),
            messages,
        };
        if !self.take(attempt) {
            let rejection =
                Rejection::new(RejectReason::Draining, "the node program is about to stop");
            self.reject_later(ids, rejection);
            return;
        }
        let this = Arc::clone(self);
        self.spawn(async move { this.run_attempt(command, stop_rx, messages_rx).await });
    }

    /// Records a new attempt, unless the program takes none any more.
    fn take(&self, attempt: Attempt) -> bool {
        let mut attempts = self.attempts();
        if self.is_closed() {
            return false;
        }
        attempts.insert(attempt.ids.epoch.get(), attempt);
        true
    }

    /// Sends an ended attempt's `job_finished` again, with a new sequence number.
    async fn resend_finished(&self, row: &LaunchRow) {
        let Some(json) = &row.finished_json else {
            return;
        };
        let event: NodeEvent = match serde_json::from_str(json) {
            Ok(event) => event,
            Err(e) => {
                tracing::error!(error = %e, "a stored job_finished cannot be read");
                return;
            }
        };
        self.ctx.events.flush().await;
        let epoch = row.lease_epoch;
        let result = self.ctx.store.commit(
            vec![NewEvent {
                event,
                node_time: Timestamp::now(),
            }],
            |tx, seqs| {
                tx.execute(
                    "UPDATE launches SET finished_seq = ?1 WHERE lease_epoch = ?2",
                    params![
                        seqs.first()
                            .map(|s| i64::try_from(s.get()).unwrap_or(i64::MAX)),
                        i64::try_from(epoch).unwrap_or(i64::MAX)
                    ],
                )
            },
        );
        match result {
            Ok((seqs, _)) => {
                if let Some(attempt) = self.attempts().get_mut(&epoch) {
                    attempt.finished_seq = seqs.first().map(|s| s.get());
                }
            }
            Err(e) => tracing::error!(error = %e, "cannot resend job_finished"),
        }
    }

    async fn run_attempt(
        self: Arc<Self>,
        command: StartJob,
        mut stop: watch::Receiver<Option<StopRequest>>,
        mut messages: mpsc::UnboundedReceiver<JobMessage>,
    ) {
        // Until the attempt is over: a machine that falls asleep ends the job, and a screen that
        // turns off may lock itself.
        let _awake = qarig_platform::KeepAwake::new(self.takes_desktop(&command));
        let ids = AttemptIds {
            job: command.job,
            attempt: command.attempt,
            epoch: command.lease_epoch,
        };
        let end = tokio::select! {
            biased;
            _ = stop_requested(&mut stop) => PrepareEnd::Stopped,
            result = self.prepare(&command) => match result {
                Ok(prepared) => PrepareEnd::Ready(Box::new(prepared)),
                Err(rejection) => PrepareEnd::Rejected(rejection),
            },
        };
        let mut prepared = match end {
            PrepareEnd::Rejected(rejection) => {
                tracing::info!(job = %ids.job, reason = ?rejection.reason, "attempt rejected");
                self.reject(ids, &rejection).await;
                self.attempts().remove(&ids.epoch.get());
                self.discard_unstarted(ids.epoch).await;
                return;
            }
            PrepareEnd::Stopped => {
                self.end_unaccepted(&command).await;
                self.discard_unstarted(ids.epoch).await;
                return;
            }
            PrepareEnd::Ready(prepared) => prepared,
        };
        // Kept open past the end, so that the agent's last export arrives; closed at once
        // if the attempt is not accepted.
        let telemetry = prepared.telemetry.take();
        if !self.accept(&command, &prepared).await {
            drop(telemetry);
            self.discard_unstarted(ids.epoch).await;
            return;
        }
        let link = telemetry.as_ref().map(Registration::session_link);
        let end = self
            .run_launched(ids, *prepared, link, stop, &mut messages)
            .await;
        // What came too late.
        messages.close();
        while let Ok(message) = messages.try_recv() {
            self.message_result(
                ids,
                message.message,
                MessageState::Failed,
                Some("the job was ending"),
            )
            .await;
        }
        let started = end
            .exit
            .as_ref()
            .is_none_or(|exit| exit.end != ProcessEnd::NotStarted);
        self.finish(ids, end).await;
        // A command used no account's quota.
        if command.agent.definition.runtime != RuntimeId::Command {
            self.ctx.attempt_ended.notify_one();
        }
        if !started {
            // Nothing ran, so the hub asks for no files.
            drop(telemetry);
            self.discard_unstarted(ids.epoch).await;
            return;
        }
        if let Some(telemetry) = telemetry {
            self.spawn(telemetry.retire_after(otlp::RETIRE_DELAY));
        }
        let pending = self
            .attempts()
            .get_mut(&ids.epoch.get())
            .map(|a| std::mem::take(&mut a.pending_collect))
            .unwrap_or_default();
        for collect in pending {
            self.collect_now(collect).await;
        }
    }

    async fn run_launched(
        self: &Arc<Self>,
        ids: AttemptIds,
        prepared: Prepared,
        telemetry: Option<SessionLink>,
        mut stop: watch::Receiver<Option<StopRequest>>,
        messages: &mut mpsc::UnboundedReceiver<JobMessage>,
    ) -> End {
        let Prepared {
            runtime,
            spec,
            dir,
            plan,
            commit,
            place,
            telemetry: _,
            mut reports,
            question_wait,
        } = prepared;
        let stop_requested_now =
            |stop: &watch::Receiver<Option<StopRequest>>| stop.borrow().is_some();
        let header = RawHeader::new(ids.job, ids.attempt, ids.epoch, runtime.id());
        let archive =
            match RawArchive::create(&dir.raw_archive(), &header, self.ctx.redactor().clone()) {
                Ok(archive) => archive,
                Err(e) => {
                    return End::not_started(
                        Outcome::InfraError,
                        stop_requested_now(&stop),
                        Some(e.to_string()),
                    );
                }
            };
        let (sink, receiver) = EventSink::channel(SESSION_EVENT_CAPACITY);
        let (signals, mut signal_rx) = mpsc::unbounded_channel();
        let runtime_id = runtime.id();
        // Gathered while the agent starts; the session's report completes it.
        let fingerprint = tokio::spawn(fprint::gather(fprint::Source {
            place,
            runtime: runtime_id.clone(),
            executable: plan.program.clone(),
            inputs: runtime.fingerprint_inputs(&spec),
            redactor: self.ctx.redactor().clone(),
            key: *self
                .ctx
                .account_hmac_key
                .read()
                .unwrap_or_else(PoisonError::into_inner),
        }));
        let only_results = Arc::new(AtomicBool::new(false));
        let setup = PumpSetup {
            ids,
            runtime: runtime_id.clone(),
            working_dir: spec.working_dir.clone(),
            model: spec.definition().model.clone(),
            commit,
            fingerprint,
            telemetry,
            only_results: only_results.clone(),
        };
        let pump = tokio::spawn(Arc::clone(self).pump(setup, receiver, signals));
        // Dropped before the session is, or its events would never end.
        let steps = sink.clone();
        let io = SessionIo {
            events: sink,
            archive: archive.clone(),
            approvals: ApprovalPolicy::for_job(&spec),
            redactor: self.ctx.redactor().clone(),
        };
        let started = Instant::now();
        let mut session = match runtime.start(plan, io).await {
            Ok(session) => session,
            Err(e) => {
                drop(steps);
                let mut pump = pump;
                if tokio::time::timeout(PUMP_DRAIN_TIMEOUT, &mut pump)
                    .await
                    .is_err()
                {
                    pump.abort();
                }
                let process = self.process_of(ids);
                let mut end = End::not_started(
                    e.outcome(),
                    stop_requested_now(&stop),
                    Some(format!("the agent could not be started: {e}")),
                );
                if let Some(process) = process {
                    end.exit = Some(ExitInfo {
                        code: None,
                        signal: None,
                        end: ProcessEnd::Killed,
                    });
                    end.tree_gone = wait_gone(process).await;
                }
                return end;
            }
        };
        let session_ref = session.session_ref();
        write_session_file(&dir, &session_ref);

        if let Some(mut files) = reports.as_mut().and_then(report::Registration::new_files) {
            let this = Arc::clone(self);
            let dir = dir.clone();
            self.spawn(async move {
                while files.recv().await.is_some() {
                    let state = this.upload_evidence(ids, &dir, false).await;
                    this.note_files(ids, CollectItem::Files, state);
                }
            });
        }
        let mut errors: Vec<String> = Vec::new();
        // Codex has connected to its MCP servers when the session starts, so a prompt is only
        // sent to it once the tools are there.
        let connects_first = runtime_id == RuntimeId::Codex;
        let mut unreachable = false;
        if let Some(reports) = &reports {
            let wait = if connects_first {
                REPORTS_CONNECT
            } else {
                CLAUDE_CONNECT_FIRST
            };
            tokio::select! {
                () = reports.connected() => {}
                () = tokio::time::sleep(wait) => unreachable = connects_first,
                _ = stop_requested(&mut stop) => {}
            }
        }
        let mut turn: Option<(TurnStatus, Option<String>)> = None;
        let mut exited: Option<ExitInfo> = None;
        let mut stopped: Option<StopRequest> = None;
        let mut timed_out = false;
        let sent = if unreachable {
            Err(RuntimeError::Agent(NO_REPORTS.to_owned()))
        } else {
            session.send(&spec.prompt).await
        };
        match sent {
            Err(_) if unreachable => errors.push(NO_REPORTS.to_owned()),
            Err(e) => errors.push(format!("the prompt could not be sent: {e}")),
            Ok(()) => {
                let mut timeout_at = spec.timeout.map(|t| started + t);
                let mut grace_until: Option<Instant> = None;
                let mut reminded_at: Option<Instant> = None;
                let connect_by = reports.as_ref().map(|_| started + REPORTS_CONNECT_LATE);
                let mut connected = false;
                let mut waiting: Option<Waiting> = None;
                // An answer that came before the agent ended the turn it asked in.
                let mut early: Option<JobMessage> = None;
                // Written to the agent, not known to be read.
                let mut unread: Vec<JobMessage> = Vec::new();
                let mut unread_until: Option<Instant> = None;
                loop {
                    // The turn is over, and nothing written to the agent opens another.
                    let mut turn_over = false;
                    tokio::select! {
                        signal = signal_rx.recv() => match signal {
                            Some(Signal::TurnEnded { status, error }) => {
                                // The turn that only added results changes nothing else.
                                if reminded_at.is_some() {
                                    break;
                                }
                                let completed = status == TurnStatus::Completed;
                                turn = Some((status, error));
                                if completed && reports.as_ref().is_some_and(|r| !r.is_connected()) {
                                    errors.push(NO_REPORTS.to_owned());
                                    unreachable = true;
                                    break;
                                }
                                if completed && !unread.is_empty() && stopped.is_none() {
                                    // The agent reads them in a turn of its own, right after.
                                    unread_until = Some(Instant::now() + UNREAD_GRACE);
                                } else {
                                    turn_over = true;
                                }
                            }
                            Some(Signal::TurnResumed) => {
                                unread_until = None;
                                turn = None;
                            }
                            Some(Signal::MessageRead(id)) => {
                                if let Some(i) = unread.iter().position(|m| m.message.to_string() == id) {
                                    let read = unread.remove(i);
                                    self.message_delivered(ids, &steps, &read).await;
                                }
                                if unread.is_empty() && unread_until.take().is_some() {
                                    turn_over = true;
                                }
                            }
                            Some(Signal::Exited(exit)) => {
                                exited = Some(exit);
                                break;
                            }
                            None => break,
                        },
                        () = wait_connected(reports.as_ref()), if !connected => connected = true,
                        () = sleep_until_opt(connect_by), if !connected && stopped.is_none() => {
                            errors.push(NO_REPORTS.to_owned());
                            unreachable = true;
                            break;
                        }
                        () = sleep_until_opt(reminded_at.map(|at| at + REMINDER_TIMEOUT)) => break,
                        () = sleep_until_opt(unread_until) => {
                            unread_until = None;
                            turn_over = true;
                        }
                        Some(message) = messages.recv() => {
                            let open = match &reports {
                                Some(reports) => reports.question().await,
                                None => None,
                            };
                            let refused = match (message.question, open, waiting) {
                                (Some(asked), Some(open), _) if asked == open && stopped.is_none() => {
                                    if waiting.is_none() {
                                        early = Some(message.clone());
                                        None
                                    } else if let Err(e) = self
                                        .answer(Talk { ids, session: session.as_mut(), steps: &steps, stop: &mut stop }, reports.as_ref(), &message, waiting.take(), &mut timeout_at)
                                        .await
                                    {
                                        errors.push(format!("the answer could not be sent to the agent: {e}"));
                                        break;
                                    } else {
                                        None
                                    }
                                }
                                (Some(_), ..) => Some("the agent does not wait for an answer to this question"),
                                (None, Some(_), _) | (None, _, Some(_)) => Some("the agent waits for the answer to its question"),
                                (None, ..) if stopped.is_some() || turn.is_some() => Some("the job was ending"),
                                (None, ..) => {
                                    self.steer(Talk { ids, session: session.as_mut(), steps: &steps, stop: &mut stop }, message.clone(), &mut unread).await;
                                    None
                                }
                            };
                            if let Some(why) = refused {
                                self.message_result(ids, message.message, MessageState::Failed, Some(why)).await;
                            }
                        }
                        () = sleep_until_opt(waiting.zip(question_wait).map(|(w, wait)| w.since + wait)) => {
                            let minutes = question_wait.unwrap_or_default().as_secs().div_ceil(60);
                            errors.push(format!("nobody answered the agent's question within {minutes} minutes"));
                            // The agent's work ended well; what it could not test counts as such.
                            turn = Some((TurnStatus::Completed, None));
                            break;
                        }
                        request = stop_requested(&mut stop), if stopped.is_none() => {
                            stopped = Some(request);
                            if waiting.is_some() {
                                break; // no turn runs
                            }
                            grace_until = Some(Instant::now() + request.grace);
                            // The grace period also bounds the request itself.
                            let _ = tokio::time::timeout(
                                request.grace,
                                self.interrupt(ids, session.as_mut()),
                            )
                            .await;
                        }
                        // Whatever happens to the turn that only adds results, the job's end
                        // is decided.
                        () = sleep_until_opt(timeout_at), if reminded_at.is_some() => break,
                        () = sleep_until_opt(timeout_at), if stopped.is_none() && waiting.is_none() && unread_until.is_none() => {
                            timed_out = true;
                            let request = StopRequest { reason: StopReason::Timeout, grace: DEFAULT_STOP_GRACE };
                            stopped = Some(request);
                            grace_until = Some(Instant::now() + request.grace);
                            // The grace period also bounds the request itself.
                            let _ = tokio::time::timeout(
                                request.grace,
                                self.interrupt(ids, session.as_mut()),
                            )
                            .await;
                        }
                        () = sleep_until_opt(grace_until) => break,
                    }
                    if !turn_over {
                        continue;
                    }
                    let completed = matches!(turn, Some((TurnStatus::Completed, _)));
                    let Some(reports) = reports.as_ref().filter(|_| completed && stopped.is_none())
                    else {
                        break;
                    };
                    if let Some(question) = reports.question().await {
                        // Not how the job ends: it goes on with the answer.
                        turn = None;
                        let now = Waiting {
                            question,
                            since: Instant::now(),
                        };
                        match early.take() {
                            Some(answer) => {
                                if let Err(e) = self
                                    .answer(
                                        Talk {
                                            ids,
                                            session: session.as_mut(),
                                            steps: &steps,
                                            stop: &mut stop,
                                        },
                                        Some(reports),
                                        &answer,
                                        Some(now),
                                        &mut timeout_at,
                                    )
                                    .await
                                {
                                    errors.push(format!(
                                        "the answer could not be sent to the agent: {e}"
                                    ));
                                    break;
                                }
                            }
                            None => waiting = Some(now),
                        }
                        continue;
                    }
                    reports.finish().await;
                    let missing = reports.missing().await;
                    if missing.is_empty() {
                        break;
                    }
                    only_results.store(true, Ordering::Relaxed);
                    if let Err(e) = session.send(&report::reminder(&missing)).await {
                        tracing::warn!(error = %e, "the agent cannot be asked for the missing results");
                        break;
                    }
                    reminded_at = Some(Instant::now());
                }
                if let Some(answer) = early {
                    self.message_result(
                        ids,
                        answer.message,
                        MessageState::Failed,
                        Some("the job was ending"),
                    )
                    .await;
                }
                for message in unread {
                    self.message_result(
                        ids,
                        message.message,
                        MessageState::Unknown,
                        Some("the agent did not say that it read it"),
                    )
                    .await;
                }
            }
        }
        drop(steps);
        let grace = if stopped.is_some() && turn.is_none() {
            Duration::from_secs(1)
        } else {
            DISPOSE_GRACE
        };
        let (disposed_exit, tree_gone) = match session.dispose(grace).await {
            Ok(exit) => (Some(exit.exit), true),
            Err(RuntimeError::Platform(PlatformError::TreeStillRunning { .. })) => {
                errors.push("the agent's process tree could not be ended".to_owned());
                (None, false)
            }
            Err(e) => {
                errors.push(format!("ending the session failed: {e}"));
                let gone = match self.process_of(ids) {
                    Some(process) => wait_gone(process).await,
                    None => true,
                };
                (None, gone)
            }
        };
        let mut pump = pump;
        let collected = match tokio::time::timeout(PUMP_DRAIN_TIMEOUT, &mut pump).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => PumpResult::default(),
            Err(_) => {
                // Nothing of the session may be committed after job_finished: the hub
                // finishes the job when it applies it.
                pump.abort();
                errors.push("the agent's last events could not be recorded in time".to_owned());
                PumpResult::default()
            }
        };
        // Signals the driver did not wait for.
        while let Ok(signal) = signal_rx.try_recv() {
            match signal {
                Signal::TurnEnded { status, error } if turn.is_none() => {
                    turn = Some((status, error));
                }
                Signal::Exited(exit) if exited.is_none() => exited = Some(exit),
                _ => {}
            }
        }
        if let Err(e) = archive.sync() {
            tracing::warn!(error = %e, "cannot sync the raw archive");
        }
        let duration_ms = u64::try_from(started.elapsed().as_millis()).ok();
        let stop_requested = stopped.is_some() || stop_requested_now(&stop);
        let outcome = if timed_out {
            Outcome::Timeout
        } else if unreachable && !stop_requested {
            Outcome::InfraError
        } else {
            match &turn {
                Some((TurnStatus::Completed, _)) => Outcome::Completed,
                Some((TurnStatus::QuotaExhausted, _)) => Outcome::QuotaExhausted,
                // The agent does not run as the job asked (Claude Code's `system/init`).
                Some((TurnStatus::IsolationFailed, error)) => {
                    if let Some(error) = error {
                        errors.insert(0, error.clone());
                    }
                    Outcome::InfraError
                }
                Some((TurnStatus::Interrupted, _)) if stop_requested => Outcome::Stopped,
                _ if stopped.is_some() => Outcome::Stopped,
                Some((_, error)) => {
                    if let Some(error) = error {
                        errors.insert(0, error.clone());
                    }
                    Outcome::AgentError
                }
                None => {
                    if errors.is_empty() {
                        errors.push("the agent exited before its turn ended".to_owned());
                    }
                    Outcome::AgentError
                }
            }
        };
        let mut exit = exited.or(disposed_exit);
        if let Some(exit) = &mut exit
            && stopped.is_some()
            && exit.end == ProcessEnd::Exited
        {
            exit.end = ProcessEnd::Interrupted;
        }
        let checks = match reports {
            Some(reports) => reports.close().await,
            None => Vec::new(),
        };
        let verdict = if checks.is_empty() {
            collected.verdict
        } else {
            self.verdict_of_checks(ids, outcome, &checks, collected.verdict)
                .await
        };
        End {
            outcome,
            verdict,
            checks,
            exit,
            stop_requested,
            duration_ms,
            error: (!errors.is_empty()).then(|| errors.join("; ")),
            tree_gone,
            quota_end: self.ctx.rate_limits_of(&runtime_id),
        }
    }

    /// Gives the agent the answer to its question: its next turn.
    /// A stop does not wait for the agent to take it.
    async fn answer(
        &self,
        talk: Talk<'_>,
        reports: Option<&report::Registration>,
        message: &JobMessage,
        waiting: Option<Waiting>,
        timeout_at: &mut Option<Instant>,
    ) -> Result<(), RuntimeError> {
        let Some(waiting) = waiting else {
            return Ok(());
        };
        let prompt = format!(
            "The answer to your question:\n\n{}\n\nGo on with your work.",
            message.text
        );
        let ids = talk.ids;
        let sent = tokio::select! {
            sent = talk.session.send(&prompt) => sent.map(|()| true),
            _ = stop_requested(talk.stop) => Ok(false),
        };
        if !matches!(sent, Ok(true)) {
            let why = Some("the agent did not take it");
            self.message_result(ids, message.message, MessageState::Unknown, why)
                .await;
            return sent.map(|_| ());
        }
        let waited = waiting.since.elapsed();
        *timeout_at = timeout_at.map(|at| at + waited);
        if let Some(reports) = reports {
            reports.answered().await;
        }
        let answered = KnownEvent::QuestionAnswered(QuestionAnsweredEvent {
            job: ids.job,
            attempt: ids.attempt,
            lease_epoch: ids.epoch,
            question: waiting.question,
            waited_ms: u64::try_from(waited.as_millis()).unwrap_or(u64::MAX),
        });
        self.ctx.events.push(answered.into()).await;
        self.message_delivered(ids, talk.steps, message).await;
        Ok(())
    }

    /// Gives a message to the agent while its turn runs. A stop does not wait for its answer.
    async fn steer(&self, talk: Talk<'_>, message: JobMessage, unread: &mut Vec<JobMessage>) {
        let id = message.message;
        let (ids, text_id) = (talk.ids, id.to_string());
        let steered = tokio::select! {
            steered = tokio::time::timeout(
                STEER_TIMEOUT,
                talk.session.steer(&text_id, &message.text),
            ) => steered.unwrap_or_else(|_| {
                Err(RuntimeError::Agent("the agent did not answer in time".to_owned()))
            }),
            _ = stop_requested(talk.stop) => {
                Err(RuntimeError::Agent("the job was stopped meanwhile".to_owned()))
            }
        };
        let (state, detail) = match steered {
            Ok(Steered::Delivered) => {
                return self.message_delivered(ids, talk.steps, &message).await;
            }
            Ok(Steered::Written) => {
                unread.push(message);
                return;
            }
            Ok(Steered::TooLate) => (
                MessageState::Failed,
                "the agent had just ended its turn".to_owned(),
            ),
            Err(e @ RuntimeError::NotImplemented(_)) => (MessageState::Failed, e.to_string()),
            Err(e) => (MessageState::Unknown, e.to_string()),
        };
        self.message_result(ids, id, state, Some(&detail)).await;
    }

    /// The agent has a message: tells the hub, and shows it among the steps.
    async fn message_delivered(&self, ids: AttemptIds, steps: &EventSink, message: &JobMessage) {
        let payload = StepPayload::Lifecycle {
            event: lifecycle::MESSAGE_RECEIVED.to_owned(),
            text: Some(message.text.clone()),
        };
        if let Err(e) = steps.step(None, MESSAGE_PARSER, payload).await {
            tracing::warn!(error = %e, "cannot record a message as a step");
        }
        self.message_result(ids, message.message, MessageState::Delivered, None)
            .await;
    }

    async fn message_result(
        &self,
        ids: AttemptIds,
        message: MessageId,
        state: MessageState,
        detail: Option<&str>,
    ) {
        self.ctx
            .events
            .push(message_event(ids, message, state, detail))
            .await;
    }

    /// Handles a `message` frame. Its id is recorded together with the event that says the
    /// node has it, so it is taken once, whatever happens. The error means that it could not be
    /// recorded (a full disk) and was not given to the agent.
    pub fn message(self: &Arc<Self>, command: JobMessage) -> Result<(), crate::db::DbError> {
        let ids = AttemptIds {
            job: command.job,
            attempt: command.attempt,
            epoch: command.lease_epoch,
        };
        let id = command.message.to_string();
        let known: bool = self.ctx.store.with_conn(|conn| {
            conn.query_row(
                "SELECT EXISTS (SELECT 1 FROM messages WHERE id = ?1)",
                [&id],
                |row| row.get(0),
            )
        })?;
        if known {
            return Ok(());
        }
        let target = self
            .attempts()
            .get(&ids.epoch.get())
            .filter(|a| a.ids == ids && a.is_active())
            .map(|a| a.messages.clone());
        let received = message_event(ids, command.message, MessageState::Received, None);
        self.ctx.store.commit(vec![received], |tx, _| {
            tx.execute(
                "INSERT INTO messages (id, lease_epoch, received_at_ms) VALUES (?1, ?2, ?3)",
                params![id, epoch_i64(ids.epoch), now_ms()],
            )
        })?;
        let message = command.message;
        if target.is_none_or(|target| target.send(command).is_err()) {
            let this = Arc::clone(self);
            self.spawn(async move {
                this.message_result(
                    ids,
                    message,
                    MessageState::Failed,
                    Some("the job's agent does not run any more"),
                )
                .await;
            });
        }
        Ok(())
    }

    /// The verdict of a job with checks: what follows from them when the agent completed its
    /// work, with the agent's own summary when it gave one that agrees; none otherwise. A
    /// verdict of the agent's that differs is said in a notice.
    async fn verdict_of_checks(
        &self,
        ids: AttemptIds,
        outcome: Outcome,
        checks: &[CheckOutcome],
        said: Option<VerdictReport>,
    ) -> Option<VerdictReport> {
        if outcome != Outcome::Completed {
            return None;
        }
        let mut report = verdict_report_of(checks)?;
        if let Some(said) = said {
            if said.verdict != report.verdict {
                let message = format!(
                    "the agent's verdict was `{}`; its checks say `{}` ({})",
                    wire_name(&said.verdict).unwrap_or_default(),
                    wire_name(&report.verdict).unwrap_or_default(),
                    report.summary
                );
                let notice =
                    self.notice(NoticeLevel::Warning, "verdict_differs", &message, Some(ids));
                self.ctx.events.push(notice).await;
            } else if !said.summary.trim().is_empty() {
                report.summary = format!("{}. {}", report.summary, said.summary);
            }
        }
        Some(report)
    }

    async fn interrupt(&self, ids: AttemptIds, session: &mut dyn AgentSession) {
        let stop_reason = self
            .attempts()
            .get(&ids.epoch.get())
            .and_then(|a| *a.stop.borrow())
            .and_then(|s| wire_name(&s.reason));
        self.set_phase(ids, AttemptPhase::Stopping);
        let _ = self.ctx.store.with_conn(|conn| {
            conn.execute(
                "UPDATE launches SET state = 'stopping', stop_requested = 1,
                        stop_reason = coalesce(stop_reason, ?1, 'timeout')
                  WHERE lease_epoch = ?2 AND state IN ('launching', 'running')",
                params![stop_reason, epoch_i64(ids.epoch)],
            )
        });
        if let Err(e) = session.interrupt().await {
            tracing::warn!(error = %e, "interrupting the agent failed");
        }
    }

    fn set_phase(&self, ids: AttemptIds, phase: AttemptPhase) {
        if let Some(attempt) = self.attempts().get_mut(&ids.epoch.get()) {
            attempt.phase = phase;
        }
    }

    fn process_of(&self, ids: AttemptIds) -> Option<ProcessIdentity> {
        self.attempts()
            .get(&ids.epoch.get())
            .and_then(|a| a.process)
    }

    /// Turns a session's events into outbox events until the session is gone.
    async fn pump(
        self: Arc<Self>,
        setup: PumpSetup,
        mut receiver: mpsc::Receiver<SessionEvent>,
        signals: mpsc::UnboundedSender<Signal>,
    ) -> PumpResult {
        let PumpSetup {
            ids,
            runtime,
            working_dir,
            model,
            commit,
            fingerprint,
            telemetry,
            only_results,
        } = setup;
        let redactor = self.ctx.redactor().clone();
        let mut result = PumpResult::default();
        let mut step_seq = 0u64;
        let mut process: Option<ProcessIdentity> = None;
        let mut session: Option<SessionId> = None;
        let mut cli_version: Option<String> = None;
        let mut details = SessionDetails::default();
        let mut base = FingerprintBase::Pending(fingerprint);
        let mut last_info: Option<SessionInfoEvent> = None;
        while let Some(event) = receiver.recv().await {
            let known = match event {
                SessionEvent::Spawned { process: spawned } => {
                    process = Some(spawned);
                    self.record_spawn(ids, spawned);
                    continue;
                }
                SessionEvent::SessionStarted {
                    session_id,
                    runtime_version,
                    transcript,
                } => {
                    self.record_session(ids, &session_id);
                    let path = |p: &std::path::Path| {
                        let text = p.to_string_lossy();
                        truncate_text(&text, MAX_PATH_BYTES).0.to_owned()
                    };
                    session = Some(session_id.clone());
                    cli_version.clone_from(&runtime_version);
                    let started = KnownEvent::JobStarted(JobStarted {
                        job: ids.job,
                        attempt: ids.attempt,
                        lease_epoch: ids.epoch,
                        session_id: Some(session_id.clone()),
                        process: process.unwrap_or(ProcessIdentity {
                            pid: 0,
                            start_time: 0,
                        }),
                        runtime_version,
                        working_directory: path(&working_dir),
                        transcript_path: transcript.as_deref().map(path),
                        model: model.clone(),
                        quota_start: self.ctx.rate_limits_of(&runtime),
                        commit: commit.clone(),
                    });
                    self.ctx.events.push(started.into()).await;
                    // After job_started, so the hub has the session when the account
                    // HMAC arrives.
                    if let Some(link) = &telemetry {
                        link.set(session_id).await;
                    }
                    continue;
                }
                SessionEvent::SessionInfo(reported) => {
                    details.merge(reported);
                    let version = details.cli_version.clone().or_else(|| cli_version.clone());
                    let parts = base.get().await.map(|base| {
                        fprint::complete(base, version.as_deref(), details.report.as_ref())
                    });
                    let info = SessionInfoEvent {
                        job: ids.job,
                        attempt: ids.attempt,
                        lease_epoch: ids.epoch,
                        session_id: session.clone(),
                        cli_version: version,
                        model: details.model.clone(),
                        billing_mode: details.billing.and_then(wire_billing),
                        account_hmac: details
                            .account_id
                            .as_deref()
                            .and_then(|id| self.account_hmac(id)),
                        env_fingerprint: parts.as_ref().map(SessionInfoEvent::fingerprint_of),
                        env_fingerprint_json: parts,
                        active_mcp: details.active_mcp.clone(),
                        truncated: false,
                    };
                    if last_info.as_ref() == Some(&info) {
                        continue;
                    }
                    last_info = Some(info.clone());
                    KnownEvent::SessionInfo(info)
                }
                SessionEvent::Step(draft)
                    if only_results.load(Ordering::Relaxed)
                        && matches!(draft.payload, StepPayload::Message { .. }) =>
                {
                    continue;
                }
                SessionEvent::MessageRead { id } => {
                    let _ = signals.send(Signal::MessageRead(id));
                    continue;
                }
                SessionEvent::TurnResumed => {
                    let _ = signals.send(Signal::TurnResumed);
                    continue;
                }
                SessionEvent::Step(draft) => {
                    // The verdict is the last turn's, not that of a turn that asked something.
                    if !only_results.load(Ordering::Relaxed)
                        && matches!(&draft.payload, StepPayload::Lifecycle { event, .. } if event == lifecycle::TURN_STARTED)
                    {
                        result.verdict = None;
                    }
                    step_seq += 1;
                    KnownEvent::Step(StepEvent {
                        job: ids.job,
                        lease_epoch: ids.epoch,
                        step: draft.into_step(ids.attempt, step_seq, &redactor),
                    })
                }
                SessionEvent::Usage(mut record) => {
                    record.raw_usage_json = limit_raw_usage(record.raw_usage_json, &redactor);
                    KnownEvent::Usage(UsageEvent {
                        job: ids.job,
                        attempt: ids.attempt,
                        lease_epoch: ids.epoch,
                        record,
                    })
                }
                SessionEvent::UsageTotals(mut totals) => {
                    totals.raw_usage_json = limit_raw_usage(totals.raw_usage_json, &redactor);
                    KnownEvent::UsageTotals(UsageTotalsEvent {
                        job: ids.job,
                        attempt: ids.attempt,
                        lease_epoch: ids.epoch,
                        totals,
                    })
                }
                SessionEvent::RateLimit(snapshot) => {
                    let snapshot = self.ctx.note_rate_limit(snapshot);
                    KnownEvent::RateLimit(RateLimitEvent {
                        job: Some(ids.job),
                        attempt: Some(ids.attempt),
                        lease_epoch: Some(ids.epoch),
                        snapshot,
                    })
                }
                SessionEvent::Verdict(_) if only_results.load(Ordering::Relaxed) => continue,
                SessionEvent::Verdict(outcome) => match outcome {
                    VerdictOutcome::Reported(report) => {
                        result.verdict = Some(report);
                        continue;
                    }
                    VerdictOutcome::Malformed { detail } => {
                        let notice = self.notice(
                            NoticeLevel::Warning,
                            "malformed_verdict",
                            &format!("the agent's verdict does not match the format: {detail}"),
                            Some(ids),
                        );
                        self.ctx.events.push(notice).await;
                        continue;
                    }
                    _ => continue,
                },
                SessionEvent::TurnEnded(end) => {
                    let (error, truncated) = match &end.error {
                        Some(error) => {
                            let (text, cut) = limit_event_text(error, &redactor);
                            (Some(text), cut)
                        }
                        None => (None, false),
                    };
                    let _ = signals.send(Signal::TurnEnded {
                        status: end.status,
                        error: error.clone(),
                    });
                    KnownEvent::TurnEnded(TurnEndedEvent {
                        job: ids.job,
                        attempt: ids.attempt,
                        lease_epoch: ids.epoch,
                        turn_id: end.turn_id,
                        status: wire_turn_status(end.status),
                        error,
                        truncated,
                    })
                }
                SessionEvent::Notice(notice) => {
                    self.ctx
                        .events
                        .push(self.notice(notice.level, &notice.code, &notice.message, Some(ids)))
                        .await;
                    continue;
                }
                SessionEvent::Exited { exit } => {
                    let _ = signals.send(Signal::Exited(exit));
                    continue;
                }
                _ => continue,
            };
            self.ctx.events.push(known.into()).await;
        }
        if let FingerprintBase::Pending(handle) = base {
            handle.abort();
        }
        result
    }

    /// `HMAC-SHA256(welcome.accountHmacKey, id)`; `None` before a hub of 1.1 sent its key.
    fn account_hmac(&self, id: &str) -> Option<AccountHmac> {
        let key = *self
            .ctx
            .account_hmac_key
            .read()
            .unwrap_or_else(PoisonError::into_inner);
        key.and_then(|key| key.account_hmac(id).ok())
            .and_then(|hex| hex.parse().ok())
    }

    fn record_spawn(&self, ids: AttemptIds, process: ProcessIdentity) {
        if process.pid == 0 {
            // Not a process (a test double); recording it would make recovery look for it.
            return;
        }
        if let Some(attempt) = self.attempts().get_mut(&ids.epoch.get()) {
            attempt.process = Some(process);
        }
        let recorded = self.ctx.store.with_conn(|conn| {
            conn.execute(
                "UPDATE launches SET pid = ?1, process_start_time = ?2 WHERE lease_epoch = ?3",
                params![
                    process.pid,
                    i64::try_from(process.start_time).unwrap_or(i64::MAX),
                    epoch_i64(ids.epoch)
                ],
            )
        });
        if let Err(e) = recorded {
            tracing::error!(error = %e, "cannot record the agent's process");
        }
    }

    fn record_session(&self, ids: AttemptIds, session_id: &SessionId) {
        {
            let mut attempts = self.attempts();
            if let Some(attempt) = attempts.get_mut(&ids.epoch.get()) {
                attempt.session_id = Some(session_id.clone());
                if attempt.phase == AttemptPhase::Launching {
                    attempt.phase = AttemptPhase::Running;
                }
            }
        }
        let _ = self.ctx.store.with_conn(|conn| {
            conn.execute(
                "UPDATE launches SET session_id = ?1, started_at_ms = ?2,
                        state = CASE state WHEN 'launching' THEN 'running' ELSE state END
                  WHERE lease_epoch = ?3",
                params![session_id.as_str(), now_ms(), epoch_i64(ids.epoch)],
            )
        });
    }

    async fn finish(&self, ids: AttemptIds, end: End) {
        if !end.tree_gone {
            // Kept busy before the end is committed, so the resources are never free
            // in between.
            let attempt = self
                .attempts()
                .get(&ids.epoch.get())
                .map(|a| (a.process, a.resources.clone()));
            if let Some((process, resources)) = attempt {
                let recorded = RecordedLaunch {
                    root: process.map(|p| qarig_platform::ProcessIdentity {
                        pid: p.pid,
                        start_time: p.start_time,
                    }),
                    boot_id: self.ctx.store.boot_id().as_str().to_owned(),
                    marker: self.ctx.store.marker(ids.epoch),
                };
                self.lingering().insert(
                    ids.epoch.get(),
                    Lingering {
                        job: ids.job,
                        resources,
                        recorded,
                    },
                );
            }
        }
        self.commit_finished(ids, end, None, "ended").await;
    }

    /// Commits `job_finished` with the end of the launch record (or, for an attempt that
    /// was never accepted, a launch record that is ended from the start).
    async fn commit_finished(
        &self,
        ids: AttemptIds,
        end: End,
        unaccepted: Option<UnacceptedRow>,
        state: &str,
    ) {
        self.ctx.events.flush().await;
        let redactor = self.ctx.redactor();
        let mut truncated = false;
        let verdict = end.verdict.map(|mut report| {
            let (summary, cut) = limit_event_text(&report.summary, redactor);
            report.summary = summary;
            truncated |= cut;
            report
        });
        let error = end.error.map(|error| {
            let (text, cut) = limit_event_text(&error, redactor);
            truncated |= cut;
            text
        });
        let finished = JobFinished {
            job: ids.job,
            attempt: ids.attempt,
            lease_epoch: ids.epoch,
            outcome: end.outcome,
            verdict: verdict.clone(),
            exit: end.exit.clone(),
            stop_requested: end.stop_requested,
            duration_ms: end.duration_ms,
            error: error.clone(),
            tree_gone: end.tree_gone,
            truncated,
            quota_end: end.quota_end.clone(),
            checks: end.checks.clone(),
        };
        let event = KnownEvent::JobFinished(finished);
        let mut finished_value = serde_json::to_value(&event).unwrap_or(Value::Null);
        redactor.redact_json(&mut finished_value);
        let finished_json = finished_value.to_string();
        let outcome = wire_name(&end.outcome);
        let verdict_name = verdict.as_ref().and_then(|v| wire_name(&v.verdict));
        let exit_code = end.exit.as_ref().and_then(|e| e.code);
        let exit_signal = end.exit.as_ref().and_then(|e| e.signal.clone());
        let process_end = end.exit.as_ref().and_then(|e| wire_name(&e.end));
        let epoch = epoch_i64(ids.epoch);
        // Retried while the failure is transient (a full disk, an I/O error): the
        // attempt stays active meanwhile (reported running, its resources held), and
        // its end is never lost.
        let mut failures = 0u32;
        let result = loop {
            let result = self.ctx.store.commit(vec![event.clone().into()], |tx, seqs| {
            let seq = seqs.first().map(|s| i64::try_from(s.get()).unwrap_or(i64::MAX));
            match &unaccepted {
                Some(row) => tx.execute(
                    "INSERT INTO launches (lease_epoch, job, attempt, task, runtime, state, boot_id,
                                           marker, stop_requested, stop_reason, ended_at_ms,
                                           outcome, process_end, tree_gone, finished_seq,
                                           finished_json, job_key)
                     VALUES (?1, ?2, ?3, ?4, ?5, 'ended', ?6, ?7, 1, ?8, ?9, ?10, ?11, 1, ?12, ?13, ?14)",
                    params![
                        epoch,
                        i64::try_from(ids.job.get()).unwrap_or(i64::MAX),
                        ids.attempt.get(),
                        row.task,
                        row.runtime,
                        self.ctx.store.boot_id().as_str(),
                        row.marker,
                        row.stop_reason,
                        now_ms(),
                        outcome,
                        process_end,
                        seq,
                        finished_json,
                        row.job_key.map(|key| key.to_hex())
                    ],
                ),
                None => tx.execute(
                    "UPDATE launches
                        SET state = ?13, ended_at_ms = ?1, outcome = ?2, verdict = ?3,
                            exit_code = ?4, exit_signal = ?5, process_end = ?6, error = ?7,
                            tree_gone = ?8, finished_seq = ?9, finished_json = ?10,
                            stop_requested = max(stop_requested, ?11),
                            stop_reason = CASE WHEN ?11 = 1 THEN coalesce(stop_reason, 'requested')
                                               ELSE stop_reason END
                      WHERE lease_epoch = ?12",
                    params![
                        now_ms(),
                        outcome,
                        verdict_name,
                        exit_code,
                        exit_signal,
                        process_end,
                        error,
                        end.tree_gone,
                        seq,
                        finished_json,
                        end.stop_requested,
                        epoch,
                        state
                    ],
                ),
            }
            });
            match result {
                Err(e) if e.is_transient() => {
                    tracing::error!(error = %e, failures, "cannot commit job_finished; retrying");
                    tokio::time::sleep(crate::db::retry_delay(failures)).await;
                    failures = failures.saturating_add(1);
                }
                other => break other,
            }
        };
        match result {
            Ok((seqs, _)) => {
                if let Some(attempt) = self.attempts().get_mut(&ids.epoch.get()) {
                    attempt.phase = AttemptPhase::Ended;
                    attempt.finished_seq = seqs.first().map(|s| s.get());
                }
                tracing::info!(job = %ids.job, epoch = ids.epoch.get(), outcome = ?end.outcome, "attempt ended");
            }
            Err(e) => tracing::error!(error = %e, "cannot commit job_finished"),
        }
    }

    /// Handles `stop_job`. Ignored for attempts the node does not know, for another
    /// epoch, and for ended ones.
    pub async fn stop_job(&self, command: &StopJob) {
        let mut attempts = self.attempts();
        let Some(attempt) = attempts.get_mut(&command.lease_epoch.get()) else {
            return;
        };
        if attempt.ids.job != command.job
            || attempt.ids.attempt != command.attempt
            || !attempt.is_active()
            || attempt.stop_requested()
        {
            return;
        }
        let request = StopRequest {
            reason: command.reason,
            grace: Duration::from_secs(u64::from(command.grace_s)),
        };
        attempt.stop.send_replace(Some(request));
        let reason = wire_name(&command.reason);
        drop(attempts);
        let _ = self.ctx.store.with_conn(|conn| {
            conn.execute(
                "UPDATE launches SET stop_requested = 1, stop_reason = ?1
                  WHERE lease_epoch = ?2 AND state IN ('launching', 'running', 'stopping')",
                params![reason, epoch_i64(command.lease_epoch)],
            )
        });
    }

    /// Attempts to report in `authenticate` and heartbeats: those being prepared or run,
    /// and ended ones whose `job_finished` the hub has not acknowledged.
    pub fn running(&self) -> Vec<RunningAttempt> {
        let mut running: Vec<RunningAttempt> = self
            .attempts()
            .values()
            .map(|a| RunningAttempt {
                job: a.ids.job,
                attempt: a.ids.attempt,
                lease_epoch: a.ids.epoch,
                job_key: a.job_key,
                phase: a.phase,
                process: a.process,
                session_id: a.session_id.clone(),
                stop_requested: a.stop_requested(),
            })
            .collect();
        if let Ok(rows) = self.ctx.store.unacknowledged_ends() {
            for row in rows {
                if running
                    .iter()
                    .any(|r| r.lease_epoch.get() == row.lease_epoch)
                {
                    continue;
                }
                running.push(RunningAttempt {
                    job: JobId::new(row.job),
                    attempt: AttemptNo::new(row.attempt),
                    lease_epoch: LeaseEpoch::new(row.lease_epoch),
                    job_key: row.job_key,
                    phase: AttemptPhase::Ended,
                    process: row
                        .pid
                        .zip(row.process_start_time)
                        .map(|(pid, start_time)| ProcessIdentity { pid, start_time }),
                    session_id: row.session_id.map(SessionId::new),
                    stop_requested: row.stop_requested,
                });
            }
        }
        running.sort_by_key(|r| r.lease_epoch);
        running
    }

    /// Forgets ended attempts whose `job_finished`, and rejected ones whose `job_rejected`, is
    /// acknowledged.
    pub fn on_ack(&self, upto: u64) {
        self.rejecting()
            .retain(|_, seq| seq.is_none_or(|seq| seq > upto));
        self.attempts()
            .retain(|_, a| a.is_active() || a.finished_seq.is_none_or(|seq| seq > upto));
    }

    /// Resources held by active attempts (except `except`) and by ended attempts whose
    /// process tree still runs.
    /// Whether the machine's desktop cannot be used, because its screen is locked.
    pub fn screen_locked(&self) -> bool {
        self.ctx.screen_locked()
    }

    /// Whether the job needs the machine's own desktop.
    fn takes_desktop(&self, command: &StartJob) -> bool {
        command.resources.iter().any(|name| {
            self.ctx
                .config
                .resources
                .get(name)
                .is_some_and(|def| def.is_desktop(name))
        })
    }

    pub fn held_resources(&self, except: Option<LeaseEpoch>) -> Vec<ResourceName> {
        let mut held: Vec<ResourceName> = self
            .attempts()
            .values()
            .filter(|a| a.is_active() && Some(a.ids.epoch) != except)
            .flat_map(|a| a.resources.iter().cloned())
            .collect();
        held.extend(
            self.lingering()
                .values()
                .flat_map(|l| l.resources.iter().cloned()),
        );
        held
    }

    /// The job holding a resource, if any: an active attempt, or an ended one whose
    /// process tree still runs.
    pub fn holder_of(&self, resource: &ResourceName) -> Option<JobId> {
        self.attempts()
            .values()
            .find(|a| a.is_active() && a.resources.contains(resource))
            .map(|a| a.ids.job)
            .or_else(|| self.lingering_holder_of(resource))
    }
}

/// What an attempt that was never accepted needs in its launch record.
struct UnacceptedRow {
    task: String,
    runtime: String,
    marker: String,
    job_key: Option<JobKey>,
    stop_reason: Option<String>,
}

/// Waits up to a few seconds for a process to be gone; returns whether it is.
async fn wait_gone(process: ProcessIdentity) -> bool {
    let identity = qarig_platform::ProcessIdentity {
        pid: process.pid,
        start_time: process.start_time,
    };
    for _ in 0..50 {
        if !identity.is_running() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    !identity.is_running()
}

fn write_session_file(dir: &JobDir, session: &SessionRef) {
    match serde_json::to_vec_pretty(session) {
        Ok(bytes) => {
            if let Err(e) = std::fs::write(dir.session_file(), bytes) {
                tracing::warn!(error = %e, "cannot write session.json");
            }
        }
        Err(e) => tracing::warn!(error = %e, "cannot encode session.json"),
    }
}

#[cfg(test)]
mod tests;
