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
//! While the agent starts, the node gathers the environment fingerprint's parts
//! ([`crate::fprint`]); when the session reports itself (`SessionEvent::SessionInfo`) it
//! sends `session_info` with them, and tells the telemetry endpoint the session id once
//! `job_started` is queued. `job_started.quotaStart` and `job_finished.quotaEnd` carry the
//! latest quota snapshots the node holds for the runtime.
//!
//! After a crash, attempts found in `launching`, `running` or `stopping` are never run
//! again: their recorded process tree is ended and they are reported `lost`.

use std::collections::{BTreeMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use colonyctl_platform::{AttemptMarker, PlatformError, RecordedLaunch, RecordedTree};
use colonyctl_protocol::domain::{AgentDefSnapshot, Outcome, RuntimeId, VerdictReport};
use colonyctl_protocol::ids::{
    ArtifactName, AttemptNo, JobId, LeaseEpoch, ResourceName, SessionId,
};
use colonyctl_protocol::node::auth::AccountHmac;
use colonyctl_protocol::node::blob::BlobRef;
use colonyctl_protocol::node::limits::MAX_PATH_BYTES;
use colonyctl_protocol::node::{
    ArtifactEvent, ArtifactKind, AttemptPhase, Collect, CollectItem, ExitInfo, JobAccepted,
    JobFinished, JobRejected, JobStarted, KnownEvent, NodeEvent, NoticeEvent, NoticeLevel,
    ProcessEnd, ProcessIdentity, RateLimitEvent, RejectReason, RunningAttempt, SessionInfoEvent,
    StartJob, StepEvent, StopJob, StopReason, TurnEndedEvent, TurnStatus as WireTurnStatus,
    UsageEvent, UsageSummaryEvent, UsageTotalsEvent,
};
use colonyctl_protocol::steps::truncate_text;
use colonyctl_protocol::usage::{BillingMode as WireBillingMode, RateLimitSnapshot};
use colonyctl_protocol::{Sha256Digest, Timestamp};
use colonyctl_runtimes::io::{VerdictOutcome, limit_event_text, limit_raw_usage};
use colonyctl_runtimes::{
    AgentSession, ApprovalPolicy, BillingMode, EventSink, JobDir, JobSpec, LaunchPlan, LoginState,
    RawArchive, RawHeader, Runtime, RuntimeError, SessionDetails, SessionEvent, SessionIo,
    SessionRef, TranscriptUsage, TurnStatus,
};
use rusqlite::params;
use serde_json::{Map, Value};
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;
use tokio::time::Instant;

use crate::blob::{UploadOwner, digest_file};
use crate::bundle;
use crate::context::Context;
use crate::fprint;
use crate::otlp::{self, Registration, SessionLink};
use crate::policy::{self, Rejection};
use crate::secrets::{FileSecrets, SECRETS_FILE_NAME};
use crate::store::{LaunchRow, NewEvent};

/// How long an agent may take to exit after its session is closed, before its tree is
/// ended.
const DISPOSE_GRACE: Duration = Duration::from_secs(10);

/// How long an agent gets after an interrupt when the stop names no grace period (the
/// node's own timeout).
const DEFAULT_STOP_GRACE: Duration = Duration::from_secs(10);

/// How long the node waits for a recorded process tree to end after a restart.
const RECOVERY_KILL_TIMEOUT: Duration = Duration::from_secs(10);

/// How long the node waits for a session's last events after it was disposed.
const PUMP_DRAIN_TIMEOUT: Duration = Duration::from_secs(10);

/// Capacity of a session's event channel.
const SESSION_EVENT_CAPACITY: usize = 256;

/// How long the node waits for the fingerprint's parts when the session reports itself.
const FINGERPRINT_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct StopRequest {
    reason: StopReason,
    grace: Duration,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct AttemptIds {
    job: JobId,
    attempt: AttemptNo,
    epoch: LeaseEpoch,
}

#[derive(Debug)]
struct Attempt {
    ids: AttemptIds,
    phase: AttemptPhase,
    process: Option<ProcessIdentity>,
    session_id: Option<SessionId>,
    stop: watch::Sender<Option<StopRequest>>,
    resources: Vec<ResourceName>,
    finished_seq: Option<u64>,
    pending_collect: Vec<Collect>,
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
    tasks: Mutex<Vec<JoinHandle<()>>>,
    /// Lease epochs whose `collect` is being carried out; a repeated `collect` for one of
    /// them (the hub asks again on every new connection until the artifact arrives) is
    /// ignored rather than uploading the same file twice at once.
    collecting: Mutex<HashSet<u64>>,
    /// Ended attempts whose process tree could not be ended (`treeGone: false`), by lease
    /// epoch: their resources stay busy until the remaining processes are gone.
    lingering: Mutex<BTreeMap<u64, Lingering>>,
}

/// An ended attempt whose process tree may still run.
#[derive(Debug, Clone)]
struct Lingering {
    job: JobId,
    resources: Vec<ResourceName>,
    recorded: RecordedLaunch,
}

/// What preparing an attempt produced.
struct Prepared {
    runtime: Arc<dyn Runtime>,
    spec: JobSpec,
    dir: JobDir,
    plan: LaunchPlan,
    /// The attempt's telemetry endpoint; dropping it closes the endpoint.
    telemetry: Option<Registration>,
}

enum PrepareEnd {
    Ready(Box<Prepared>),
    Rejected(Rejection),
    Stopped,
}

/// What the driver learns from the session's events.
enum Signal {
    TurnEnded {
        status: TurnStatus,
        error: Option<String>,
    },
    Exited(ExitInfo),
}

/// How an upload through the blob endpoint ended.
enum Upload {
    /// The hub has the file: its digest and size.
    Done(Sha256Digest, u64),
    /// The file could not be read, or the hub refused it; a notice says why.
    Failed,
    /// The node is shutting down before the file was uploaded.
    Abandoned,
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
        }
    }
}

/// What the event pump of an attempt needs besides the session's events.
struct PumpSetup {
    ids: AttemptIds,
    runtime: RuntimeId,
    working_dir: PathBuf,
    model: Option<String>,
    /// The fingerprint's parts that do not depend on the agent, being gathered.
    fingerprint: JoinHandle<Map<String, Value>>,
    /// Tells the attempt's telemetry endpoint the session id.
    telemetry: Option<SessionLink>,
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

fn now_ms() -> i64 {
    i64::try_from(Timestamp::now().unix_millis()).unwrap_or(i64::MAX)
}

fn epoch_i64(epoch: LeaseEpoch) -> i64 {
    i64::try_from(epoch.get()).unwrap_or(i64::MAX)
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

async fn sleep_until_opt(deadline: Option<Instant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(deadline).await,
        None => std::future::pending().await,
    }
}

/// The `job_rejected` reason for a runtime error while preparing.
fn runtime_rejection(error: &RuntimeError) -> Rejection {
    let reason = error.reject_reason().unwrap_or(match error {
        RuntimeError::NotImplemented(_) => RejectReason::RuntimeUnavailable,
        RuntimeError::Io { .. } => RejectReason::WorkspaceUnavailable,
        _ => RejectReason::InvalidRequest,
    });
    Rejection::new(reason, error.to_string())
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
            tasks: Mutex::new(Vec::new()),
            collecting: Mutex::new(HashSet::new()),
            lingering: Mutex::new(BTreeMap::new()),
        })
    }

    fn lingering(&self) -> MutexGuard<'_, BTreeMap<u64, Lingering>> {
        self.lingering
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
                colonyctl_platform::recorded_tree_alive(&recorded, &boot),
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

    fn spawn(&self, task: impl Future<Output = ()> + Send + 'static) {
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
    async fn commit_now(&self, events: Vec<NewEvent>) {
        self.ctx.events.flush().await;
        let mut failures = 0u32;
        loop {
            match self.ctx.store.append(events.clone()) {
                Ok(_) => return,
                Err(e) if e.is_transient() => {
                    tracing::error!(error = %e, failures, "cannot commit events; retrying");
                    tokio::time::sleep(crate::db::retry_delay(failures)).await;
                    failures = failures.saturating_add(1);
                }
                Err(e) => {
                    tracing::error!(error = %e, "cannot commit events");
                    return;
                }
            }
        }
    }

    fn notice(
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
            reason: rejection.reason,
            detail: Some(detail),
            truncated,
        })
        .into()
    }

    /// Handles a `start_job` frame, given as received so that the snapshot's hash is
    /// checked on the JSON the hub sent.
    pub async fn start_job(self: &Arc<Self>, raw: &Value) {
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
            self.commit_now(vec![notice]).await;
            return;
        };
        let agent = raw.get("agent").cloned().unwrap_or(Value::Null);
        if AgentDefSnapshot::verify_received(&agent).is_err() {
            let rejection = Rejection::new(
                RejectReason::InvalidRequest,
                "the definition snapshot's hash does not match its content",
            );
            self.reject_unless_known(ids, &rejection).await;
            return;
        }
        match serde_json::from_value::<StartJob>(raw.clone()) {
            Ok(command) => self.handle_start(command).await,
            Err(e) => {
                let rejection = Rejection::new(
                    RejectReason::InvalidRequest,
                    format!("invalid start_job: {e}"),
                );
                self.reject_unless_known(ids, &rejection).await;
            }
        }
    }

    /// Rejects an attempt the node has not seen yet (a known one is never rejected: it
    /// is being prepared, runs, or has ended).
    async fn reject_unless_known(&self, ids: AttemptIds, rejection: &Rejection) {
        let known = self.attempts().contains_key(&ids.epoch.get())
            || matches!(self.ctx.store.launch(ids.epoch), Ok(Some(_)));
        if !known {
            let event = self.rejected(ids, rejection);
            self.commit_now(vec![event]).await;
        }
    }

    async fn handle_start(self: &Arc<Self>, command: StartJob) {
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
        match self.ctx.store.launch(ids.epoch) {
            Ok(Some(row)) => {
                if row.job != ids.job.get() || row.attempt != ids.attempt.get() {
                    let notice = self.notice(
                        NoticeLevel::Warning,
                        "epoch_reused",
                        "a start_job names a lease epoch this node knows for another attempt",
                        Some(ids),
                    );
                    self.commit_now(vec![notice]).await;
                } else if row.state == "ended" || row.state == "lost" {
                    self.resend_finished(&row).await;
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
            let event = self.rejected(ids, &rejection);
            self.commit_now(vec![event]).await;
            return;
        }
        if let Err(e) = self.ctx.store.note_start_job(ids.job, ids.epoch) {
            tracing::error!(error = %e, "cannot record the start_job");
        }
        if let Some(rejection) = self.admission() {
            let event = self.rejected(ids, &rejection);
            self.commit_now(vec![event]).await;
            return;
        }
        let (stop, stop_rx) = watch::channel(None);
        self.attempts().insert(
            ids.epoch.get(),
            Attempt {
                ids,
                phase: AttemptPhase::Preparing,
                process: None,
                session_id: None,
                stop,
                resources: command.resources.clone(),
                finished_seq: None,
                pending_collect: Vec::new(),
            },
        );
        let this = Arc::clone(self);
        self.spawn(async move { this.run_attempt(command, stop_rx).await });
    }

    /// Capacity and disk checks before preparing.
    fn admission(&self) -> Option<Rejection> {
        let active = self.attempts().values().filter(|a| a.is_active()).count();
        let max = usize::try_from(self.ctx.config.node.max_parallel).unwrap_or(usize::MAX);
        if active >= max {
            return Some(Rejection::new(
                RejectReason::Capacity,
                format!("this node runs {active} of {max} attempts already"),
            ));
        }
        let min_free = self.ctx.config.node.min_free_disk_bytes;
        if min_free > 0
            && colonyctl_platform::free_disk_bytes(&self.ctx.data_dir)
                .is_ok_and(|free| free < min_free)
        {
            return Some(Rejection::new(
                RejectReason::DiskFull,
                "the data directory's disk is below its free-space watermark",
            ));
        }
        None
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
    ) {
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
                let event = self.rejected(ids, &rejection);
                self.commit_now(vec![event]).await;
                self.attempts().remove(&ids.epoch.get());
                return;
            }
            PrepareEnd::Stopped => {
                self.end_unaccepted(&command).await;
                return;
            }
            PrepareEnd::Ready(prepared) => prepared,
        };
        // Kept open past the end, so that the agent's last export arrives; closed at once
        // if the attempt is not accepted.
        let telemetry = prepared.telemetry.take();
        if !self.accept(&command, &prepared).await {
            return;
        }
        let link = telemetry.as_ref().map(Registration::session_link);
        let end = self.run_launched(ids, *prepared, link, stop).await;
        self.finish(ids, end).await;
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

    /// Preparation: nothing runs, every failure is a rejection.
    async fn prepare(&self, command: &StartJob) -> Result<Prepared, Rejection> {
        let config = &self.ctx.config;
        policy::check_definition(config, &command.agent)?;
        let runtime_id = &command.agent.definition.runtime;
        let runtime = self.ctx.runtimes.get(runtime_id).ok_or_else(|| {
            Rejection::new(
                RejectReason::RuntimeUnavailable,
                format!("runtime `{runtime_id}` is not available on this node"),
            )
        })?;
        let info = runtime.detect().await;
        if !info.installed {
            return Err(Rejection::new(
                RejectReason::RuntimeUnavailable,
                format!(
                    "runtime `{runtime_id}` is not installed{}",
                    info.warnings
                        .first()
                        .map(|w| format!(": {w}"))
                        .unwrap_or_default()
                ),
            ));
        }
        if info.login == LoginState::LoggedOut {
            return Err(Rejection::new(
                RejectReason::RuntimeNotLoggedIn,
                format!("runtime `{runtime_id}` is not logged in"),
            ));
        }
        let skills = &command.agent.definition.skills;
        if !skills.is_empty() && !runtime.capabilities().skills {
            // The hub offers such jobs only to nodes that report skills for the runtime.
            let names: Vec<&str> = skills.iter().map(|skill| skill.name.as_str()).collect();
            return Err(Rejection::new(
                RejectReason::UnsupportedOption,
                format!(
                    "runtime `{runtime_id}` does not run skills on this node; the agent uses: {}",
                    names.join(", ")
                ),
            ));
        }
        let working_dir =
            policy::resolve_workspace(config, &self.ctx.data_dir, &command.workspace)?;
        let held = self.held_resources(Some(command.lease_epoch));
        policy::take_resources(config, &command.resources, &held).await?;

        let dir = JobDir::for_attempt(
            &self.ctx.data_dir,
            command.job,
            command.attempt,
            command.lease_epoch,
        );
        dir.create().map_err(|e| runtime_rejection(&e))?;
        let dir_path = dir.path().to_string_lossy().into_owned();
        let recorded = self.ctx.store.with_conn(|conn| {
            conn.execute(
                "INSERT OR IGNORE INTO job_dirs (path, lease_epoch, job, attempt, created_at_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![
                    dir_path,
                    epoch_i64(command.lease_epoch),
                    i64::try_from(command.job.get()).unwrap_or(i64::MAX),
                    command.attempt.get(),
                    now_ms()
                ],
            )
        });
        if let Err(e) = recorded {
            return Err(Rejection::new(
                RejectReason::WorkspaceUnavailable,
                format!("cannot record the job directory: {e}"),
            ));
        }
        // Into `skills/<name>/`, where the runtime finds them.
        bundle::install(&self.ctx, command, &dir).await?;
        let marker = AttemptMarker::new(
            &self.ctx.store.instance_id().to_string(),
            command.lease_epoch.get(),
        );
        let telemetry = self.ctx.telemetry.as_ref().map(|receiver| {
            let owner = otlp::Owner {
                job: command.job,
                attempt: command.attempt,
                epoch: command.lease_epoch,
            };
            receiver.register(owner, &dir, runtime.telemetry())
        });
        let endpoint = telemetry.as_ref().map(Registration::endpoint);
        let spec = JobSpec::from_start_job(command, working_dir, endpoint, marker);
        let plan = runtime
            .prepare(&spec, &dir)
            .await
            .map_err(|e| runtime_rejection(&e))?;
        dir.write_plan(&plan).map_err(|e| runtime_rejection(&e))?;
        let secrets_path = self.ctx.data_dir.join(SECRETS_FILE_NAME);
        let secrets = FileSecrets::load(&secrets_path)
            .map_err(|e| Rejection::new(RejectReason::InvalidRequest, e.to_string()))?;
        for name in secrets.names() {
            if let Some(value) = colonyctl_runtimes::SecretSource::secret(&secrets, name) {
                self.ctx.redactor().add(&value);
            }
        }
        let plan = plan
            .resolve_secrets(&secrets, self.ctx.redactor())
            .map_err(|e| runtime_rejection(&e))?;
        Ok(Prepared {
            runtime,
            spec,
            dir,
            plan,
            telemetry,
        })
    }

    /// Commits `launching` with `job_accepted`, unless a stop arrived first. Returns
    /// whether the attempt was accepted.
    async fn accept(&self, command: &StartJob, prepared: &Prepared) -> bool {
        let ids = AttemptIds {
            job: command.job,
            attempt: command.attempt,
            epoch: command.lease_epoch,
        };
        self.ctx.events.flush().await;
        let resources = serde_json::to_string(&command.resources).unwrap_or_else(|_| "[]".into());
        let working_dir = prepared.spec.working_dir.to_string_lossy().into_owned();
        let runtime = command.agent.definition.runtime.to_string();
        let marker = prepared.spec.marker.value().to_owned();
        // The phase is decided under the attempts lock; the commit runs outside it, so
        // heartbeats and stop_job never wait for the database. A stop that arrives in
        // between is seen by the run like any later stop.
        let launching = {
            let mut attempts = self.attempts();
            let Some(attempt) = attempts.get_mut(&ids.epoch.get()) else {
                return false;
            };
            if attempt.stop_requested() {
                false
            } else {
                attempt.phase = AttemptPhase::Launching;
                true
            }
        };
        let result = if !launching {
            None
        } else {
            {
                let event = KnownEvent::JobAccepted(JobAccepted {
                    job: ids.job,
                    attempt: ids.attempt,
                    lease_epoch: ids.epoch,
                });
                Some(self.ctx.store.commit(vec![event.into()], |tx, _| {
                    tx.execute(
                        "INSERT INTO launches (lease_epoch, job, attempt, task, runtime, state,
                                               resources_json, working_dir, boot_id, marker,
                                               timeout_s, accepted_at_ms)
                         VALUES (?1, ?2, ?3, ?4, ?5, 'launching', ?6, ?7, ?8, ?9, ?10, ?11)",
                        params![
                            epoch_i64(ids.epoch),
                            i64::try_from(ids.job.get()).unwrap_or(i64::MAX),
                            ids.attempt.get(),
                            command.task.as_str(),
                            runtime,
                            resources,
                            working_dir,
                            self.ctx.store.boot_id().as_str(),
                            marker,
                            command
                                .timeout_s
                                .filter(|t| *t > 0)
                                .map(|t| i64::try_from(t).unwrap_or(i64::MAX)),
                            now_ms()
                        ],
                    )
                }))
            }
        };
        match result {
            Some(Ok(_)) => true,
            None => {
                self.end_unaccepted(command).await;
                false
            }
            Some(Err(e)) => {
                tracing::error!(error = %e, "cannot commit launching");
                let rejection = Rejection::new(
                    RejectReason::Capacity,
                    format!("the node could not record the launch: {e}"),
                );
                let event = self.rejected(ids, &rejection);
                self.commit_now(vec![event]).await;
                self.attempts().remove(&ids.epoch.get());
                false
            }
        }
    }

    /// Ends an attempt stopped while it was being prepared: `stopped`, never started.
    async fn end_unaccepted(&self, command: &StartJob) {
        let ids = AttemptIds {
            job: command.job,
            attempt: command.attempt,
            epoch: command.lease_epoch,
        };
        let marker = AttemptMarker::new(
            &self.ctx.store.instance_id().to_string(),
            command.lease_epoch.get(),
        );
        let row = UnacceptedRow {
            task: command.task.as_str().to_owned(),
            runtime: command.agent.definition.runtime.to_string(),
            marker: marker.value().to_owned(),
            stop_reason: self
                .attempts()
                .get(&ids.epoch.get())
                .and_then(|a| *a.stop.borrow())
                .and_then(|s| wire_name(&s.reason)),
        };
        let end = End::not_started(Outcome::Stopped, true, None);
        self.commit_finished(ids, end, Some(row), "ended").await;
    }

    async fn run_launched(
        self: &Arc<Self>,
        ids: AttemptIds,
        prepared: Prepared,
        telemetry: Option<SessionLink>,
        mut stop: watch::Receiver<Option<StopRequest>>,
    ) -> End {
        let Prepared {
            runtime,
            spec,
            dir,
            plan,
            telemetry: _,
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
            runtime: runtime_id.clone(),
            executable: plan.program.clone(),
            working_dir: spec.working_dir.clone(),
            inputs: runtime.fingerprint_inputs(&spec),
            redactor: self.ctx.redactor().clone(),
            key: *self
                .ctx
                .account_hmac_key
                .read()
                .unwrap_or_else(PoisonError::into_inner),
        }));
        let setup = PumpSetup {
            ids,
            runtime: runtime_id.clone(),
            working_dir: spec.working_dir.clone(),
            model: spec.definition().model.clone(),
            fingerprint,
            telemetry,
        };
        let pump = tokio::spawn(Arc::clone(self).pump(setup, receiver, signals));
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

        let mut errors: Vec<String> = Vec::new();
        let mut turn: Option<(TurnStatus, Option<String>)> = None;
        let mut exited: Option<ExitInfo> = None;
        let mut stopped: Option<StopRequest> = None;
        let mut timed_out = false;
        match session.send(&spec.prompt).await {
            Err(e) => errors.push(format!("the prompt could not be sent: {e}")),
            Ok(()) => {
                let timeout_at = spec.timeout.map(|t| started + t);
                let mut grace_until: Option<Instant> = None;
                loop {
                    tokio::select! {
                        signal = signal_rx.recv() => match signal {
                            Some(Signal::TurnEnded { status, error }) => {
                                turn = Some((status, error));
                                break;
                            }
                            Some(Signal::Exited(exit)) => {
                                exited = Some(exit);
                                break;
                            }
                            None => break,
                        },
                        request = stop_requested(&mut stop), if stopped.is_none() => {
                            stopped = Some(request);
                            grace_until = Some(Instant::now() + request.grace);
                            // The grace period also bounds the request itself.
                            let _ = tokio::time::timeout(
                                request.grace,
                                self.interrupt(ids, session.as_mut()),
                            )
                            .await;
                        }
                        () = sleep_until_opt(timeout_at), if stopped.is_none() => {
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
                }
            }
        }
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
        End {
            outcome,
            verdict: collected.verdict,
            exit,
            stop_requested,
            duration_ms,
            error: (!errors.is_empty()).then(|| errors.join("; ")),
            tree_gone,
            quota_end: self.ctx.rate_limits_of(&runtime_id),
        }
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
            fingerprint,
            telemetry,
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
                SessionEvent::Step(draft) => {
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
                    self.ctx.note_rate_limit(snapshot.clone());
                    KnownEvent::RateLimit(RateLimitEvent {
                        job: Some(ids.job),
                        attempt: Some(ids.attempt),
                        lease_epoch: Some(ids.epoch),
                        snapshot,
                    })
                }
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
                    root: process.map(|p| colonyctl_platform::ProcessIdentity {
                        pid: p.pid,
                        start_time: p.start_time,
                    }),
                    boot_id: self.ctx.store.boot_id().as_str().to_owned(),
                    marker: AttemptMarker::new(
                        &self.ctx.store.instance_id().to_string(),
                        ids.epoch.get(),
                    ),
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
                                           finished_json)
                     VALUES (?1, ?2, ?3, ?4, ?5, 'ended', ?6, ?7, 1, ?8, ?9, ?10, ?11, 1, ?12, ?13)",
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
                        finished_json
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

    /// Handles `collect`: uploads the attempt's files once it has ended. Ignored for
    /// attempts the node does not know and for another epoch.
    pub async fn collect(self: &Arc<Self>, command: Collect) {
        {
            let mut attempts = self.attempts();
            if let Some(attempt) = attempts.get_mut(&command.lease_epoch.get()) {
                if attempt.ids.job != command.job || attempt.ids.attempt != command.attempt {
                    return;
                }
                if attempt.is_active() {
                    attempt.pending_collect.push(command);
                    return;
                }
            }
        }
        match self.ctx.store.launch(command.lease_epoch) {
            Ok(Some(row))
                if row.job == command.job.get() && row.attempt == command.attempt.get() => {}
            _ => return,
        }
        let this = Arc::clone(self);
        self.spawn(async move { this.collect_now(command).await });
    }

    async fn collect_now(&self, command: Collect) {
        let epoch = command.lease_epoch.get();
        if !self
            .collecting
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(epoch)
        {
            return;
        }
        self.collect_items(command).await;
        self.collecting
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&epoch);
    }

    async fn collect_items(&self, command: Collect) {
        let ids = AttemptIds {
            job: command.job,
            attempt: command.attempt,
            epoch: command.lease_epoch,
        };
        let dir = JobDir::for_attempt(&self.ctx.data_dir, ids.job, ids.attempt, ids.epoch);
        // `otel` last: it waits until the attempt's telemetry endpoint is closed, which
        // must not hold back the other items.
        let mut items = command.items;
        items.sort_by_key(|item| *item == CollectItem::Otel);
        for item in items {
            match item {
                CollectItem::RawOutput => {
                    let name = ArtifactName::new(JobDir::RAW_ARCHIVE_FILE_NAME);
                    self.upload_artifact(
                        ids,
                        &dir.raw_archive(),
                        ArtifactKind::RawOutput,
                        name,
                        Some("application/x-ndjson".to_owned()),
                    )
                    .await;
                }
                CollectItem::Transcript => self.collect_transcripts(ids, &dir).await,
                CollectItem::Otel => self.collect_telemetry(ids, &dir).await,
                // An item of a later version: the others are still uploaded.
                _ => tracing::debug!(job = %ids.job, ?item, "unknown collect item skipped"),
            }
        }
    }

    /// Uploads the files the runtime returns for the attempt's session, as masked copies,
    /// and sends the usage the runtime reads from them ([`Runtime::transcript_usage`]):
    /// the `usage` events, then one `usage_summary` per source, then the `artifact`
    /// events. The summaries go before the artifacts because the hub asks for a
    /// transcript again, on every new connection, until its artifact arrived: should the
    /// node stop in between, the usage is read and sent again (the hub deduplicates it).
    async fn collect_transcripts(&self, ids: AttemptIds, dir: &JobDir) {
        let session: Option<SessionRef> = std::fs::read(dir.session_file())
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok());
        let Some(session) = session else {
            let notice = self.notice(
                NoticeLevel::Info,
                "no_transcript",
                "the attempt has no recorded session",
                Some(ids),
            );
            self.ctx.events.push(notice).await;
            return;
        };
        let runtime = self.ctx.runtimes.get(&session.runtime);
        let artifacts = match &runtime {
            Some(runtime) => runtime.collect(&session).await,
            None => Err(RuntimeError::UnknownRuntime(session.runtime.clone())),
        };
        let artifacts = match artifacts {
            Ok(artifacts) => artifacts,
            Err(e) => {
                let notice = self.notice(
                    NoticeLevel::Info,
                    "collect_unsupported",
                    &format!("transcripts cannot be collected: {e}"),
                    Some(ids),
                );
                self.ctx.events.push(notice).await;
                return;
            }
        };
        let mut uploaded = Vec::new();
        let mut usage: Vec<TranscriptUsage> = Vec::new();
        for artifact in artifacts {
            // Masked copy in the job directory; the upload is of the copy.
            let copy = dir.artifacts_dir().join(artifact.name.as_str());
            let masked = std::fs::read(&artifact.path)
                .map(|bytes| self.ctx.redactor().redact(&bytes).into_owned())
                .and_then(|bytes| std::fs::write(&copy, &bytes).map(|()| bytes));
            let masked = match masked {
                Ok(bytes) => bytes,
                Err(e) => {
                    let notice = self.notice(
                        NoticeLevel::Warning,
                        "collect_failed",
                        &format!("cannot read `{}`: {e}", artifact.name.as_str()),
                        Some(ids),
                    );
                    self.ctx.events.push(notice).await;
                    continue;
                }
            };
            let blob = match self
                .upload_blob(ids, &copy, artifact.kind, &artifact.name)
                .await
            {
                // The node is shutting down: the hub asks again on the next connection.
                Upload::Abandoned => return,
                Upload::Failed => None,
                Upload::Done(sha256, size) => Some((sha256, size)),
            };
            // Read also when the hub refused the file: the usage stands on its own.
            if let Some(read) = runtime
                .as_ref()
                .and_then(|runtime| runtime.transcript_usage(&session, &artifact, &masked))
            {
                if read.unreadable > 0 {
                    let notice = self.notice(
                        NoticeLevel::Warning,
                        "transcript_unreadable",
                        &format!(
                            "{} line(s) of `{}` could not be read for usage; the first: {}",
                            read.unreadable,
                            artifact.name.as_str(),
                            read.problem.as_deref().unwrap_or("unknown")
                        ),
                        Some(ids),
                    );
                    self.ctx.events.push(notice).await;
                }
                match usage.iter_mut().find(|u| u.source == read.source) {
                    Some(same) => same.records.extend(read.records),
                    None => usage.push(read),
                }
            }
            if let Some((sha256, size)) = blob {
                uploaded.push((artifact, sha256, size));
            }
        }
        for read in usage {
            self.send_transcript_usage(ids, read).await;
        }
        for (artifact, sha256, size) in uploaded {
            self.report_artifact(
                ids,
                artifact.kind,
                artifact.name,
                artifact.media_type,
                sha256,
                size,
            )
            .await;
        }
    }

    /// Sends the usage read from an attempt's transcripts: one `usage` event per record
    /// (a request id once), then `usage_summary` with how many were sent and how many
    /// the outbox had to drop meanwhile.
    async fn send_transcript_usage(&self, ids: AttemptIds, read: TranscriptUsage) {
        let mut seen = HashSet::new();
        let mut sent = 0u64;
        for mut record in read.records {
            if !seen.insert(record.request_id.clone()) {
                continue;
            }
            record.raw_usage_json = limit_raw_usage(record.raw_usage_json, self.ctx.redactor());
            let event = KnownEvent::Usage(UsageEvent {
                job: ids.job,
                attempt: ids.attempt,
                lease_epoch: ids.epoch,
                record,
            });
            self.ctx.events.push(event.into()).await;
            sent += 1;
        }
        let dropped = self.ctx.store.take_dropped_usage(ids.epoch, read.source);
        let summary = KnownEvent::UsageSummary(UsageSummaryEvent {
            job: ids.job,
            attempt: ids.attempt,
            lease_epoch: ids.epoch,
            source: read.source,
            records: sent.saturating_sub(dropped),
            dropped,
        });
        self.ctx.events.push(summary.into()).await;
    }

    /// Uploads the attempt's telemetry archive once its endpoint is closed, as a masked
    /// copy (secrets registered since the requests arrived are masked too). Nothing when
    /// the agent sent nothing; not a notice, since the hub asks again on every connection
    /// for a week until an artifact arrives.
    async fn collect_telemetry(&self, ids: AttemptIds, dir: &JobDir) {
        if let Some(receiver) = &self.ctx.telemetry {
            receiver.wait_closed(ids.epoch).await;
        }
        let archive = dir.telemetry_dir().join(otlp::ARCHIVE_FILE_NAME);
        let bytes = match std::fs::read(&archive) {
            Ok(bytes) if !bytes.is_empty() => bytes,
            Ok(_) => {
                tracing::debug!(job = %ids.job, "no telemetry to collect");
                return;
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                tracing::debug!(job = %ids.job, "no telemetry to collect");
                return;
            }
            Err(e) => {
                let notice = self.notice(
                    NoticeLevel::Warning,
                    "collect_failed",
                    &format!("cannot read `{}`: {e}", otlp::ARCHIVE_FILE_NAME),
                    Some(ids),
                );
                self.ctx.events.push(notice).await;
                return;
            }
        };
        let copy = dir.artifacts_dir().join(otlp::ARCHIVE_FILE_NAME);
        if let Err(e) = std::fs::write(&copy, self.ctx.redactor().redact(&bytes)) {
            let notice = self.notice(
                NoticeLevel::Warning,
                "collect_failed",
                &format!("cannot copy `{}`: {e}", otlp::ARCHIVE_FILE_NAME),
                Some(ids),
            );
            self.ctx.events.push(notice).await;
            return;
        }
        self.upload_artifact(
            ids,
            &copy,
            ArtifactKind::Otel,
            ArtifactName::new(otlp::ARCHIVE_FILE_NAME),
            Some(otlp::ARCHIVE_MEDIA_TYPE.to_owned()),
        )
        .await;
    }

    /// Uploads a file through the blob endpoint and reports it with an `artifact` event
    /// ([`Executor::upload_blob`], [`Executor::report_artifact`]).
    async fn upload_artifact(
        &self,
        ids: AttemptIds,
        path: &std::path::Path,
        kind: ArtifactKind,
        name: ArtifactName,
        media_type: Option<String>,
    ) {
        if let Upload::Done(sha256, size) = self.upload_blob(ids, path, kind, &name).await {
            self.report_artifact(ids, kind, name, media_type, sha256, size)
                .await;
        }
    }

    /// Uploads a file through the blob endpoint, resuming and retrying on every new
    /// connection until it succeeds or the hub refuses it (a notice says so).
    async fn upload_blob(
        &self,
        ids: AttemptIds,
        path: &std::path::Path,
        kind: ArtifactKind,
        name: &ArtifactName,
    ) -> Upload {
        let (sha256, size) = match digest_file(path).await {
            Ok(digest) => digest,
            Err(e) => {
                let notice = self.notice(
                    NoticeLevel::Warning,
                    "collect_failed",
                    &format!("cannot read `{}`: {e}", name.as_str()),
                    Some(ids),
                );
                self.ctx.events.push(notice).await;
                return Upload::Failed;
            }
        };
        let owner = UploadOwner {
            job: ids.job,
            attempt: ids.attempt,
            lease_epoch: ids.epoch,
            kind,
        };
        let mut connections = self.ctx.blobs.connections();
        loop {
            connections.borrow_and_update();
            match self.ctx.blobs.upload(path, &sha256, size, owner).await {
                Ok(()) => return Upload::Done(sha256, size),
                Err(e) if e.is_retryable() => {
                    tracing::info!(error = %e, "upload deferred to the next connection");
                    if connections.changed().await.is_err() {
                        return Upload::Abandoned;
                    }
                }
                Err(e) => {
                    let notice = self.notice(
                        NoticeLevel::Warning,
                        "upload_failed",
                        &format!("uploading `{}` failed: {e}", name.as_str()),
                        Some(ids),
                    );
                    self.ctx.events.push(notice).await;
                    return Upload::Failed;
                }
            }
        }
    }

    /// Reports an uploaded file with an `artifact` event; for the raw archive, also
    /// records its size and digest.
    async fn report_artifact(
        &self,
        ids: AttemptIds,
        kind: ArtifactKind,
        name: ArtifactName,
        media_type: Option<String>,
        sha256: Sha256Digest,
        size: u64,
    ) {
        if kind == ArtifactKind::RawOutput {
            let _ = self.ctx.store.with_conn(|conn| {
                conn.execute(
                    "UPDATE job_dirs SET raw_archive_bytes = ?1, raw_archive_sha256 = ?2
                      WHERE lease_epoch = ?3",
                    params![
                        i64::try_from(size).unwrap_or(i64::MAX),
                        sha256.to_hex(),
                        epoch_i64(ids.epoch)
                    ],
                )
            });
        }
        let event = KnownEvent::Artifact(ArtifactEvent {
            job: ids.job,
            attempt: ids.attempt,
            lease_epoch: ids.epoch,
            artifact_kind: kind,
            name,
            blob: BlobRef {
                sha256,
                size,
                media_type,
            },
        });
        self.ctx.events.push(event.into()).await;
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

    /// Forgets ended attempts whose `job_finished` is acknowledged.
    pub fn on_ack(&self, upto: u64) {
        self.attempts()
            .retain(|_, a| a.is_active() || a.finished_seq.is_none_or(|seq| seq > upto));
    }

    /// Resources held by active attempts (except `except`) and by ended attempts whose
    /// process tree still runs.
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

    /// Startup recovery: every attempt left in `launching`, `running` or `stopping` by an
    /// earlier run is ended (its recorded process tree killed, or found by its marker) and
    /// reported `lost`. Nothing is started again.
    pub async fn recover(&self) {
        let rows = match self.ctx.store.open_launches() {
            Ok(rows) => rows,
            Err(e) => {
                tracing::error!(error = %e, "cannot read launch records");
                return;
            }
        };
        let instance = self.ctx.store.instance_id().to_string();
        let boot = self.ctx.store.boot_id().as_str().to_owned();
        for row in rows {
            let recorded = RecordedLaunch {
                root: row
                    .pid
                    .filter(|pid| *pid != 0)
                    .zip(row.process_start_time)
                    .map(|(pid, start_time)| colonyctl_platform::ProcessIdentity {
                        pid,
                        start_time,
                    }),
                boot_id: row.boot_id.clone(),
                marker: AttemptMarker::new(&instance, row.lease_epoch),
            };
            let tree =
                colonyctl_platform::kill_recorded_tree(&recorded, &boot, RECOVERY_KILL_TIMEOUT)
                    .await;
            let tree_gone = matches!(tree, Ok(RecordedTree::Gone | RecordedTree::Killed));
            if let Err(e) = &tree {
                tracing::warn!(error = %e, epoch = row.lease_epoch, "a recorded process tree may still run");
            }
            if !tree_gone {
                self.lingering().insert(
                    row.lease_epoch,
                    Lingering {
                        job: JobId::new(row.job),
                        resources: row.resources.iter().map(ResourceName::new).collect(),
                        recorded: recorded.clone(),
                    },
                );
            }
            let ids = AttemptIds {
                job: JobId::new(row.job),
                attempt: AttemptNo::new(row.attempt),
                epoch: LeaseEpoch::new(row.lease_epoch),
            };
            let end = End {
                outcome: Outcome::Lost,
                verdict: None,
                exit: Some(ExitInfo {
                    code: None,
                    signal: None,
                    end: ProcessEnd::Unknown,
                }),
                stop_requested: row.stop_requested,
                duration_ms: None,
                error: Some(
                    "the node program stopped while the attempt was running; it is not run again"
                        .to_owned(),
                ),
                tree_gone,
                // Recovered after a restart: the node holds no quota of that time.
                quota_end: None,
            };
            self.commit_finished(ids, end, None, "lost").await;
        }
    }
}

/// What an attempt that was never accepted needs in its launch record.
struct UnacceptedRow {
    task: String,
    runtime: String,
    marker: String,
    stop_reason: Option<String>,
}

/// Waits up to a few seconds for a process to be gone; returns whether it is.
async fn wait_gone(process: ProcessIdentity) -> bool {
    let identity = colonyctl_platform::ProcessIdentity {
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
