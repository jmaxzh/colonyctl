//! The executor driven with a fake runtime: no agent is started (one test starts a
//! stand-in process tree).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use qarig_protocol::config::NodeConfig;
use qarig_protocol::domain::{
    Permissions, ResolvedAgentDef, RuntimeId, SnapshotMcpServer, SnapshotRequirements, VerdictMode,
    WorkspaceSpec,
};
use qarig_protocol::ids::{AgentName, BootId, TaskId};
use qarig_protocol::steps::StepPayload;
use qarig_runtimes::{
    AgentRequest, Artifact, Decision, EnvValue, FingerprintInput, InputFormat, QuotaSnapshot,
    RuntimeInfo, RuntimeRegistry, SessionExit, TurnEnd,
};
use tokio::sync::Notify;

use super::*;
use crate::blob::BlobClient;
use crate::store::{OutboxLimits, Store};
use crate::writer::EventQueue;

/// What the fake agent does with its turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Script {
    /// A step, a verdict, the turn completes.
    Complete,
    /// Waits for an interrupt, then the turn ends interrupted.
    Hang,
    /// The process exits before the turn ends.
    Crash,
}

struct FakeRuntime {
    installed: bool,
    script: Script,
    gate: Option<Arc<Notify>>,
    starts: AtomicUsize,
    leak: Option<String>,
    /// The telemetry endpoint of every job `prepare` saw.
    telemetry_seen: std::sync::Mutex<Vec<Option<qarig_runtimes::TelemetryEndpoint>>>,
    /// What the session reports about itself once started, if anything.
    details: Option<SessionDetails>,
    /// The runtime's fingerprint inputs.
    inputs: Vec<FingerprintInput>,
    /// A quota snapshot the session observes during its turn.
    rate_limit: Option<RateLimitSnapshot>,
    /// How often the account's quota was read.
    quota_reads: AtomicUsize,
    /// How long reading it takes, and how many readings came to their end.
    quota_takes: Duration,
    quota_done: AtomicUsize,
}

impl FakeRuntime {
    fn new(script: Script) -> Self {
        Self {
            installed: true,
            script,
            gate: None,
            starts: AtomicUsize::new(0),
            leak: None,
            telemetry_seen: std::sync::Mutex::new(Vec::new()),
            details: None,
            inputs: Vec::new(),
            rate_limit: None,
            quota_reads: AtomicUsize::new(0),
            quota_takes: Duration::ZERO,
            quota_done: AtomicUsize::new(0),
        }
    }
}

struct FakeSession {
    io: SessionIo,
    script: Script,
    leak: Option<String>,
    session: SessionRef,
    rate_limit: Option<RateLimitSnapshot>,
}

#[async_trait]
impl Runtime for FakeRuntime {
    fn id(&self) -> RuntimeId {
        RuntimeId::Codex
    }

    async fn detect(&self) -> qarig_runtimes::RuntimeInfo {
        RuntimeInfo {
            installed: self.installed,
            version: Some("0.0.1".into()),
            login: LoginState::LoggedIn,
            ..RuntimeInfo::not_installed(self.id())
        }
    }

    async fn quota(&self) -> Option<QuotaSnapshot> {
        self.quota_reads.fetch_add(1, Ordering::SeqCst);
        if !self.quota_takes.is_zero() {
            tokio::time::sleep(self.quota_takes).await;
        }
        self.quota_done.fetch_add(1, Ordering::SeqCst);
        Some(QuotaSnapshot {
            runtime: self.id(),
            observed_at: Timestamp::now(),
            plan: None,
            windows: vec![quota(5.0)],
            raw: Value::Null,
        })
    }

    async fn prepare(&self, job: &JobSpec, dir: &JobDir) -> Result<LaunchPlan, RuntimeError> {
        if let Some(gate) = &self.gate {
            gate.notified().await;
        }
        self.telemetry_seen
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(job.telemetry.clone());
        let mcp_env = job
            .definition()
            .mcp
            .iter()
            .map(|(server, def)| {
                let vars = def
                    .env
                    .iter()
                    .map(|(k, v)| (k.clone(), EnvValue::from_definition(v)))
                    .collect();
                (server.clone(), vars)
            })
            .collect();
        Ok(LaunchPlan {
            runtime: self.id(),
            program: PathBuf::from("fake-agent"),
            args: vec![],
            env: job.base_env().into_iter().collect(),
            mcp_env,
            env_remove: vec![],
            cwd: job.working_dir.clone(),
            files: vec![],
            copies: vec![],
            session: serde_json::json!({ "jobDir": dir.path() }),
        })
    }

    async fn start(
        &self,
        plan: LaunchPlan,
        io: SessionIo,
    ) -> Result<Box<dyn AgentSession>, RuntimeError> {
        self.starts.fetch_add(1, Ordering::SeqCst);
        io.events
            .emit(SessionEvent::Spawned {
                process: ProcessIdentity {
                    pid: 0,
                    start_time: 0,
                },
            })
            .await?;
        let session_id = SessionId::new("thread-1");
        io.events
            .emit(SessionEvent::SessionStarted {
                session_id: session_id.clone(),
                runtime_version: Some("0.0.1".into()),
                transcript: None,
            })
            .await?;
        if let Some(details) = &self.details {
            io.events
                .emit(SessionEvent::SessionInfo(details.clone()))
                .await?;
        }
        let job_dir: PathBuf = serde_json::from_value(plan.session["jobDir"].clone())
            .map_err(|e| RuntimeError::InvalidPlan(e.to_string()))?;
        Ok(Box::new(FakeSession {
            io,
            script: self.script,
            leak: self.leak.clone(),
            rate_limit: self.rate_limit.clone(),
            session: SessionRef {
                runtime: RuntimeId::Codex,
                job: JobId::new(1),
                attempt: AttemptNo::FIRST,
                lease_epoch: LeaseEpoch::new(1),
                session_id,
                job_dir,
                working_dir: plan.cwd,
                transcript: None,
                runtime_version: None,
            },
        }))
    }

    async fn collect(&self, _session: &SessionRef) -> Result<Vec<Artifact>, RuntimeError> {
        Ok(Vec::new())
    }

    fn telemetry(&self) -> Option<Arc<dyn qarig_runtimes::TelemetryMapper>> {
        Some(Arc::new(qarig_runtimes::codex::CodexTelemetry))
    }

    fn fingerprint_inputs(&self, _job: &JobSpec) -> Vec<FingerprintInput> {
        self.inputs.clone()
    }
}

#[async_trait]
impl AgentSession for FakeSession {
    fn session_id(&self) -> &SessionId {
        &self.session.session_id
    }

    fn session_ref(&self) -> SessionRef {
        self.session.clone()
    }

    async fn send(&mut self, prompt: &str) -> Result<(), RuntimeError> {
        self.io
            .archive
            .append(qarig_runtimes::Direction::Sent, prompt.as_bytes())?;
        match self.script {
            Script::Complete => {
                let text = match &self.leak {
                    Some(secret) => format!("the token is {secret}"),
                    None => "done".to_owned(),
                };
                self.io
                    .events
                    .step(None, "fake/1", StepPayload::Message { markdown: text })
                    .await?;
                if let Some(snapshot) = &self.rate_limit {
                    self.io
                        .events
                        .emit(SessionEvent::RateLimit(snapshot.clone()))
                        .await?;
                }
                self.io
                    .events
                    .emit(SessionEvent::Verdict(VerdictOutcome::parse(Some(
                        r#"{"verdict":"passed","summary":"ok"}"#,
                    ))))
                    .await?;
                self.io
                    .events
                    .emit(SessionEvent::TurnEnded(TurnEnd {
                        turn_id: None,
                        status: TurnStatus::Completed,
                        error: None,
                    }))
                    .await
            }
            Script::Hang => Ok(()),
            Script::Crash => {
                self.io
                    .events
                    .emit(SessionEvent::Exited {
                        exit: ExitInfo {
                            code: Some(3),
                            signal: None,
                            end: ProcessEnd::Exited,
                        },
                    })
                    .await
            }
        }
    }

    async fn interrupt(&mut self) -> Result<(), RuntimeError> {
        self.io
            .events
            .emit(SessionEvent::TurnEnded(TurnEnd {
                turn_id: None,
                status: TurnStatus::Interrupted,
                error: None,
            }))
            .await
    }

    async fn on_request(&mut self, request: AgentRequest) -> Result<Decision, RuntimeError> {
        Ok(self.io.approvals.decide(&request))
    }

    async fn dispose(self: Box<Self>, _grace: Duration) -> Result<SessionExit, RuntimeError> {
        Ok(SessionExit {
            exit: ExitInfo {
                code: Some(0),
                signal: None,
                end: ProcessEnd::Exited,
            },
        })
    }
}

struct Harness {
    executor: Arc<Executor>,
    ctx: Arc<Context>,
    runtime: Arc<FakeRuntime>,
    work: PathBuf,
    _dir: tempfile::TempDir,
}

fn harness_with(runtime: FakeRuntime, configure: impl FnOnce(&mut NodeConfig)) -> Harness {
    let (ctx, runtime, work, dir) = harness_parts(runtime, configure);
    let ctx = Arc::new(ctx);
    Harness {
        executor: Executor::new(ctx.clone()),
        ctx,
        runtime,
        work,
        _dir: dir,
    }
}

/// A harness whose node runs a telemetry receiver.
async fn telemetry_harness(script: Script) -> Harness {
    let (ctx, runtime, work, dir) = harness_parts(FakeRuntime::new(script), |_| {});
    let receiver = otlp::Receiver::start(
        ctx.events.clone(),
        ctx.store.clone(),
        ctx.account_hmac_key.clone(),
    )
    .await
    .unwrap_or_else(|e| panic!("{e}"));
    let ctx = Arc::new(ctx.with_telemetry(receiver));
    Harness {
        executor: Executor::new(ctx.clone()),
        ctx,
        runtime,
        work,
        _dir: dir,
    }
}

fn harness_parts(
    runtime: FakeRuntime,
    configure: impl FnOnce(&mut NodeConfig),
) -> (Context, Arc<FakeRuntime>, PathBuf, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
    let node_dir = dir.path().join("home").join("node");
    let work = dir.path().join("work");
    std::fs::create_dir_all(&node_dir).unwrap_or_else(|e| panic!("{e}"));
    std::fs::create_dir_all(&work).unwrap_or_else(|e| panic!("{e}"));
    let mut config = NodeConfig::default();
    config.policy.allowed_runtimes = vec![RuntimeId::Codex];
    config.policy.max_permissions = Permissions::WorkspaceWrite;
    config.policy.workspace_roots = vec![work.clone()];
    config.policy.mcp_commands = vec!["mobile-mcp".into()];
    config.policy.mcp_secrets = vec!["MOBILE_TOKEN".into()];
    config.node.max_parallel = 2;
    config.node.min_free_disk_bytes = 0;
    configure(&mut config);
    let conn = crate::db::open_in_memory().unwrap_or_else(|e| panic!("{e}"));
    let store = Arc::new(
        Store::open(
            conn,
            BootId::new("boot-1"),
            qarig_runtimes::Redactor::default(),
            OutboxLimits::default(),
        )
        .unwrap_or_else(|e| panic!("{e}")),
    );
    let (events, _writer) = EventQueue::start(store.clone());
    let runtime = Arc::new(runtime);
    let mut registry = RuntimeRegistry::new();
    registry.register(runtime.clone());
    let url = url::Url::parse("ws://127.0.0.1:9/v1/node").unwrap_or_else(|e| panic!("{e}"));
    let mut ctx = Context::new(
        store,
        events,
        config,
        node_dir,
        registry,
        BlobClient::new(&url),
    );
    ctx.worktrees.git = crate::testgit::TestGit::new(dir.path()).runner();
    (ctx, runtime, work, dir)
}

fn harness(script: Script) -> Harness {
    harness_with(FakeRuntime::new(script), |_| {})
}

impl Harness {
    fn start_job(&self, job: u64, epoch: u64) -> StartJob {
        start_job_in(&self.work, job, epoch, Permissions::WorkspaceWrite)
    }

    async fn send(&self, command: &StartJob) {
        let raw = serde_json::to_value(command).unwrap_or_else(|e| panic!("{e}"));
        self.executor.start_job(&raw);
    }

    async fn settle(&self) {
        self.executor.idle().await;
        self.ctx.events.flush().await;
    }

    /// Every outbox event as JSON, in sequence order.
    fn events(&self) -> Vec<Value> {
        self.ctx
            .store
            .with_conn(|conn| {
                let mut select = conn.prepare("SELECT event_json FROM outbox ORDER BY seq")?;
                select
                    .query_map([], |row| row.get::<_, String>(0))?
                    .collect::<rusqlite::Result<Vec<_>>>()
            })
            .unwrap_or_default()
            .iter()
            .filter_map(|json| serde_json::from_str(json).ok())
            .collect()
    }

    fn kinds(&self) -> Vec<String> {
        self.events()
            .iter()
            .map(|e| e["kind"].as_str().unwrap_or_default().to_owned())
            .collect()
    }

    fn of_kind(&self, kind: &str) -> Vec<Value> {
        self.events()
            .into_iter()
            .filter(|e| e["kind"] == kind)
            .collect()
    }

    async fn wait_for_phase(&self, epoch: u64, phase: AttemptPhase) {
        for _ in 0..200 {
            if self
                .executor
                .running()
                .iter()
                .any(|r| r.lease_epoch.get() == epoch && r.phase == phase)
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("attempt {epoch} never reached {phase:?}");
    }
}

fn start_job_in(work: &Path, job: u64, epoch: u64, permissions: Permissions) -> StartJob {
    let definition = ResolvedAgentDef {
        runtime: RuntimeId::Codex,
        model: Some("gpt-test".into()),
        effort: None,
        instructions: Some("Test it.".into()),
        skills: vec![],
        mcp: BTreeMap::new(),
        permissions,
        requires: SnapshotRequirements::default(),
        verdict: VerdictMode::Structured,
        user_plugins: false,
    };
    StartJob {
        job: JobId::new(job),
        task: TaskId::new("cli:1"),
        attempt: AttemptNo::FIRST,
        lease_epoch: LeaseEpoch::new(epoch),
        job_key: None,
        agent: AgentDefSnapshot::new(AgentName::new("tester"), false, definition)
            .unwrap_or_else(|e| panic!("{e}")),
        workspace: WorkspaceSpec::Directory {
            path: work.to_string_lossy().into_owned(),
        },
        prompt: "Check the login page.".into(),
        checks: vec![],
        bundles: vec![],
        resources: vec![],
        timeout_s: None,
        question_wait_s: None,
        continues: None,
        code: None,
        files: vec![],
    }
}

fn quota(used_percent: f64) -> RateLimitSnapshot {
    RateLimitSnapshot {
        runtime: RuntimeId::Codex,
        limit_id: "primary".into(),
        plan: Some("pro".into()),
        window_minutes: Some(300),
        used: None,
        limit: None,
        used_percent: Some(used_percent),
        resets_at: None,
        observed_at: Timestamp::now(),
        status: None,
        credits: None,
        spend_limit_reached: None,
        main: None,
    }
}

/// The session's report becomes `session_info` with the session id, the account's HMAC
/// and the environment fingerprint; `job_started` and `job_finished` carry the quota
/// the node held for the runtime at the time.
#[tokio::test]
async fn a_session_report_becomes_session_info_with_the_fingerprint() {
    let mut runtime = FakeRuntime::new(Script::Complete);
    let config_dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
    let config = config_dir.path().join("config.toml");
    std::fs::write(&config, "model = \"m\"\n[env]\nAPI_TOKEN = \"tok-77\"\n")
        .unwrap_or_else(|e| panic!("{e}"));
    runtime.inputs = vec![
        FingerprintInput::new("codex-home/config.toml", &config, InputFormat::Toml),
        FingerprintInput::new(
            "codex-home/AGENTS.md",
            config_dir.path().join("AGENTS.md"),
            InputFormat::Plain,
        ),
    ];
    let mut details = SessionDetails::default();
    details.cli_version = Some("0.0.2".into());
    details.model = Some("gpt-served".into());
    details.billing = Some(BillingMode::Subscription);
    details.account_id = Some("acct-0042".into());
    details.active_mcp = Some(vec![qarig_protocol::node::ActiveMcpServer {
        name: "mobile".into(),
        status: "ready".into(),
    }]);
    details.report = serde_json::json!({ "mcpServers": [{ "name": "mobile" }] })
        .as_object()
        .cloned();
    runtime.details = Some(details);
    runtime.rate_limit = Some(quota(20.0));
    let h = harness_with(runtime, |_| {});
    let key = qarig_protocol::node::auth::AccountHmacKey::from_bytes([9; 32]);
    h.ctx.set_account_hmac_key(Some(key));
    h.ctx.note_rate_limit(quota(10.0));
    h.send(&h.start_job(1, 1)).await;
    h.settle().await;
    assert_eq!(
        h.kinds(),
        vec![
            "job_accepted",
            "job_started",
            "session_info",
            "step",
            "rate_limit",
            "turn_ended",
            "job_finished"
        ]
    );
    let info = &h.of_kind("session_info")[0];
    assert_eq!(info["sessionId"], "thread-1");
    assert_eq!(info["cliVersion"], "0.0.2");
    assert_eq!(info["model"], "gpt-served");
    assert_eq!(info["billingMode"], "subscription");
    assert_eq!(
        info["accountHmac"],
        key.account_hmac("acct-0042").unwrap_or_default().as_str()
    );
    assert_eq!(info["activeMcp"][0]["name"], "mobile");
    let parts = info["envFingerprintJson"]
        .as_object()
        .cloned()
        .unwrap_or_else(|| panic!("no fingerprint parts: {info}"));
    assert_eq!(
        info["envFingerprint"],
        SessionInfoEvent::fingerprint_of(&parts).to_hex().as_str()
    );
    assert_eq!(parts["cli"]["version"], "0.0.2");
    assert_eq!(parts["report"]["mcpServers"][0]["name"], "mobile");
    assert_eq!(parts["inputs"][0]["label"], "codex-home/config.toml");
    assert!(parts["inputs"][0]["sha256"].is_string());
    assert_eq!(parts["inputs"][1]["missing"], true);
    let text = info.to_string();
    for private in [
        "acct-0042",
        "tok-77",
        &config_dir.path().to_string_lossy().replace('\\', "\\\\"),
        &h.work.to_string_lossy().replace('\\', "\\\\"),
    ] {
        assert!(!text.contains(private), "{private} in {text}");
    }

    let started = &h.of_kind("job_started")[0];
    assert_eq!(started["quotaStart"][0]["usedPercent"], 10.0);
    let finished = &h.of_kind("job_finished")[0];
    assert_eq!(finished["quotaEnd"][0]["usedPercent"], 20.0);
}

/// Without a session report there is no `session_info`, and without quota snapshots no
/// `quotaStart` or `quotaEnd`.
#[tokio::test]
async fn nothing_is_reported_that_the_node_does_not_know() {
    let h = harness(Script::Complete);
    h.send(&h.start_job(1, 1)).await;
    h.settle().await;
    assert!(h.of_kind("session_info").is_empty());
    assert!(h.of_kind("job_started")[0]["quotaStart"].is_null());
    assert!(h.of_kind("job_finished")[0]["quotaEnd"].is_null());
}

fn stop(job: u64, epoch: u64) -> StopJob {
    StopJob {
        job: JobId::new(job),
        attempt: AttemptNo::FIRST,
        lease_epoch: LeaseEpoch::new(epoch),
        reason: StopReason::Requested,
        grace_s: 5,
    }
}

mod worktrees;

#[tokio::test]
async fn an_attempt_runs_and_reports_its_end() {
    let h = harness(Script::Complete);
    h.send(&h.start_job(1, 1)).await;
    h.settle().await;
    let kinds = h.kinds();
    assert_eq!(
        kinds,
        vec![
            "job_accepted",
            "job_started",
            "step",
            "turn_ended",
            "job_finished"
        ],
        "{kinds:?}"
    );
    let finished = &h.of_kind("job_finished")[0];
    assert_eq!(finished["outcome"], "completed");
    assert_eq!(finished["verdict"]["verdict"], "passed");
    assert_eq!(finished["treeGone"], true);
    assert_eq!(finished["stopRequested"], false);
    let started = &h.of_kind("job_started")[0];
    assert_eq!(started["sessionId"], "thread-1");
    assert_eq!(started["model"], "gpt-test");
    let step = &h.of_kind("step")[0];
    assert_eq!(step["step"]["seq"], 1);

    let row = h
        .ctx
        .store
        .launch(LeaseEpoch::new(1))
        .unwrap_or_else(|e| panic!("{e}"))
        .unwrap_or_else(|| panic!("no launch record"));
    assert_eq!(row.state, "ended");
    let dir = JobDir::for_attempt(
        &h.ctx.data_dir,
        JobId::new(1),
        AttemptNo::FIRST,
        LeaseEpoch::new(1),
    );
    assert!(dir.raw_archive().is_file());
    assert!(dir.session_file().is_file());

    // Reported as ended until the hub acknowledges job_finished.
    let running = h.executor.running();
    assert_eq!(running.len(), 1);
    assert_eq!(running[0].phase, AttemptPhase::Ended);
    let stream = h.ctx.store.stream();
    let ack = qarig_protocol::node::Ack {
        stream_id: stream.stream_id,
        generation: stream.generation,
        upto_seq: qarig_protocol::ids::Seq::new(5),
    };
    assert!(matches!(
        h.ctx.store.ack(&ack),
        Ok(crate::store::AckOutcome::Acked { upto: 5, .. })
    ));
    h.executor.on_ack(5);
    assert!(h.executor.running().is_empty());
}

#[tokio::test]
async fn a_repeated_start_job_never_starts_the_attempt_twice() {
    let h = harness(Script::Hang);
    let command = h.start_job(1, 1);
    h.send(&command).await;
    h.wait_for_phase(1, AttemptPhase::Running).await;
    h.send(&command).await;
    h.executor.stop_job(&stop(1, 1)).await;
    h.settle().await;
    assert_eq!(h.runtime.starts.load(Ordering::SeqCst), 1);
    assert_eq!(h.of_kind("job_accepted").len(), 1);
    assert_eq!(h.of_kind("job_finished").len(), 1);

    // Once ended, the same job_finished is sent again with a new sequence number.
    h.send(&command).await;
    h.settle().await;
    let finished = h.of_kind("job_finished");
    assert_eq!(finished.len(), 2);
    assert_eq!(finished[0], finished[1]);
    assert_eq!(h.runtime.starts.load(Ordering::SeqCst), 1);
    assert_eq!(finished[0]["outcome"], "stopped");
    assert_eq!(finished[0]["stopRequested"], true);
    assert_eq!(finished[0]["exit"]["end"], "interrupted");
}

#[tokio::test]
async fn a_stop_while_preparing_ends_the_attempt_unstarted() {
    let gate = Arc::new(Notify::new());
    let runtime = FakeRuntime {
        gate: Some(gate.clone()),
        ..FakeRuntime::new(Script::Complete)
    };
    let h = harness_with(runtime, |_| {});
    let command = h.start_job(1, 1);
    h.send(&command).await;
    let running = h.executor.running();
    assert_eq!(running.len(), 1);
    assert_eq!(running[0].phase, AttemptPhase::Preparing);
    h.executor.stop_job(&stop(1, 1)).await;
    h.settle().await;
    assert_eq!(h.kinds(), vec!["job_finished"]);
    let finished = &h.of_kind("job_finished")[0];
    assert_eq!(finished["outcome"], "stopped");
    assert_eq!(finished["exit"]["end"], "not_started");
    assert_eq!(h.runtime.starts.load(Ordering::SeqCst), 0);
    // A start_job that arrives later does not start it either.
    gate.notify_waiters();
    h.send(&command).await;
    h.settle().await;
    assert_eq!(h.kinds(), vec!["job_finished", "job_finished"]);
    assert_eq!(h.runtime.starts.load(Ordering::SeqCst), 0);
}

/// An attempt gets its own telemetry endpoint, named after it, which still takes the
/// agent's last export after the attempt ended and closes 10 seconds later with the
/// telemetry usage source reported complete. A node without a receiver gives none.
#[tokio::test]
async fn attempts_get_a_telemetry_endpoint_that_outlives_them_briefly() {
    use opentelemetry_proto::tonic::collector::logs::v1::ExportLogsServiceRequest;
    use opentelemetry_proto::tonic::common::v1::{AnyValue, KeyValue, any_value};
    use opentelemetry_proto::tonic::logs::v1::{LogRecord, ResourceLogs, ScopeLogs};
    use prost::Message as _;

    let h = telemetry_harness(Script::Complete).await;
    h.send(&h.start_job(1, 1)).await;
    for _ in 0..200 {
        h.ctx.events.flush().await;
        if h.kinds().iter().any(|k| k == "job_finished") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let seen = h
        .runtime
        .telemetry_seen
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    let endpoint = seen
        .first()
        .cloned()
        .flatten()
        .unwrap_or_else(|| panic!("no endpoint in {seen:?}"));
    assert!(
        endpoint.base_url.starts_with("http://127.0.0.1:") && endpoint.base_url.contains("/otlp/"),
        "{}",
        endpoint.base_url
    );
    assert_eq!(
        endpoint.resource_attributes,
        vec![
            ("qarig.job_id".to_owned(), "1".to_owned()),
            ("qarig.attempt".to_owned(), "1".to_owned()),
        ]
    );

    let text = |key: &str, value: &str| KeyValue {
        key: key.to_owned(),
        value: Some(AnyValue {
            value: Some(any_value::Value::StringValue(value.to_owned())),
        }),
        ..KeyValue::default()
    };
    let int = |key: &str, value: i64| KeyValue {
        key: key.to_owned(),
        value: Some(AnyValue {
            value: Some(any_value::Value::IntValue(value)),
        }),
        ..KeyValue::default()
    };
    let request = ExportLogsServiceRequest {
        resource_logs: vec![ResourceLogs {
            scope_logs: vec![ScopeLogs {
                log_records: vec![LogRecord {
                    attributes: vec![
                        text("event.name", "codex.sse_event"),
                        text("conversation.id", "thread-1"),
                        int("input_token_count", 10),
                        int("output_token_count", 2),
                    ],
                    ..LogRecord::default()
                }],
                ..ScopeLogs::default()
            }],
            ..ResourceLogs::default()
        }],
    };
    let http = reqwest::Client::new();
    let url = format!("{}/v1/logs", endpoint.base_url);
    let post = || {
        http.post(&url)
            .header("content-type", "application/x-protobuf")
            .body(request.encode_to_vec())
            .send()
    };
    let status = post().await.map(|r| r.status().as_u16()).ok();
    assert_eq!(status, Some(200), "still open after the attempt ended");

    // The endpoint closes 10 seconds after the end (the clock is moved on).
    tokio::time::pause();
    h.settle().await;
    tokio::time::resume();
    let kinds = h.kinds();
    let at = |kind: &str| kinds.iter().position(|k| k == kind);
    assert!(at("job_finished") < at("otel"), "{kinds:?}");
    assert_eq!(
        kinds.last().map(String::as_str),
        Some("usage_summary"),
        "{kinds:?}"
    );
    let summary = h.of_kind("usage_summary");
    assert_eq!(summary[0]["records"], 1);
    let status = post().await.map(|r| r.status().as_u16()).ok();
    assert_eq!(status, Some(404), "closed");
    let dir = JobDir::for_attempt(
        &h.ctx.data_dir,
        JobId::new(1),
        AttemptNo::FIRST,
        LeaseEpoch::new(1),
    );
    let archive = std::fs::metadata(dir.telemetry_dir().join(otlp::ARCHIVE_FILE_NAME));
    assert!(archive.is_ok_and(|m| m.len() > 0));

    let plain = harness(Script::Complete);
    plain.send(&plain.start_job(2, 2)).await;
    plain.settle().await;
    let seen = plain
        .runtime
        .telemetry_seen
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    assert_eq!(seen, vec![None]);
}

#[tokio::test]
async fn stops_and_commands_for_unknown_attempts_are_ignored() {
    let h = harness(Script::Complete);
    h.executor.stop_job(&stop(9, 9)).await;
    h.executor
        .collect(Collect {
            job: JobId::new(9),
            attempt: AttemptNo::FIRST,
            lease_epoch: LeaseEpoch::new(9),
            items: vec![CollectItem::RawOutput],
        })
        .await;
    h.settle().await;
    assert!(h.kinds().is_empty());
}

#[tokio::test]
async fn older_epochs_are_rejected_as_stale() {
    let h = harness(Script::Complete);
    h.send(&h.start_job(1, 5)).await;
    h.settle().await;
    h.send(&h.start_job(1, 4)).await;
    h.settle().await;
    let rejected = h.of_kind("job_rejected");
    assert_eq!(rejected.len(), 1);
    assert_eq!(rejected[0]["reason"], "stale_epoch");
    assert_eq!(rejected[0]["leaseEpoch"], 4);
    let position = h.ctx.store.position().unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(position.highest_lease_epoch, Some(LeaseEpoch::new(5)));
}

#[tokio::test]
async fn preparation_failures_are_rejected_with_their_reason() {
    let h = harness_with(FakeRuntime::new(Script::Complete), |c| {
        c.node.max_parallel = 8
    });
    // Above the node's maximum permissions.
    h.send(&start_job_in(&h.work, 1, 1, Permissions::FullAccess))
        .await;
    // Outside the workspace roots.
    let mut outside = h.start_job(2, 2);
    outside.workspace = WorkspaceSpec::Directory {
        path: h.ctx.data_dir.to_string_lossy().into_owned(),
    };
    h.send(&outside).await;
    // A secret the node does not have.
    let mut secret = h.start_job(3, 3);
    secret.agent.definition.mcp.insert(
        "mobile".into(),
        SnapshotMcpServer {
            command: Some("mobile-mcp".into()),
            env: BTreeMap::from([("TOKEN".into(), "${node:MOBILE_TOKEN}".into())]),
            ..SnapshotMcpServer::default()
        },
    );
    secret.agent = AgentDefSnapshot::new(
        secret.agent.name.clone(),
        false,
        secret.agent.definition.clone(),
    )
    .unwrap_or_else(|e| panic!("{e}"));
    h.send(&secret).await;
    // A secret the node's policy does not list.
    let mut unlisted = h.start_job(5, 5);
    unlisted.agent.definition.mcp.insert(
        "mobile".into(),
        SnapshotMcpServer {
            command: Some("mobile-mcp".into()),
            env: BTreeMap::from([("TOKEN".into(), "${node:OTHER_TOKEN}".into())]),
            ..SnapshotMcpServer::default()
        },
    );
    unlisted.agent = AgentDefSnapshot::new(
        unlisted.agent.name.clone(),
        false,
        unlisted.agent.definition.clone(),
    )
    .unwrap_or_else(|e| panic!("{e}"));
    h.send(&unlisted).await;
    // A snapshot whose hash does not match.
    let mut forged = serde_json::to_value(h.start_job(4, 4)).unwrap_or_default();
    forged["agent"]["definition"]["permissions"] = "read-only".into();
    h.executor.start_job(&forged);
    h.settle().await;

    let reasons: BTreeMap<u64, String> = h
        .of_kind("job_rejected")
        .iter()
        .map(|e| {
            (
                e["job"].as_u64().unwrap_or_default(),
                e["reason"].as_str().unwrap_or_default().to_owned(),
            )
        })
        .collect();
    assert_eq!(reasons.get(&1).map(String::as_str), Some("policy_denied"));
    assert_eq!(reasons.get(&2).map(String::as_str), Some("policy_denied"));
    assert_eq!(reasons.get(&3).map(String::as_str), Some("invalid_request"));
    assert_eq!(reasons.get(&4).map(String::as_str), Some("invalid_request"));
    assert_eq!(reasons.get(&5).map(String::as_str), Some("policy_denied"));
    assert!(h.of_kind("job_accepted").is_empty());
    assert_eq!(h.runtime.starts.load(Ordering::SeqCst), 0);
    assert!(h.executor.running().is_empty());
}

#[tokio::test]
async fn a_missing_runtime_and_full_capacity_are_rejected() {
    let runtime = FakeRuntime {
        installed: false,
        ..FakeRuntime::new(Script::Complete)
    };
    let h = harness_with(runtime, |_| {});
    h.send(&h.start_job(1, 1)).await;
    h.settle().await;
    assert_eq!(
        h.of_kind("job_rejected")[0]["reason"],
        "runtime_unavailable"
    );

    let h = harness_with(FakeRuntime::new(Script::Hang), |c| c.node.max_parallel = 1);
    h.send(&h.start_job(1, 1)).await;
    h.send(&h.start_job(2, 2)).await;
    h.wait_for_phase(1, AttemptPhase::Running).await;
    h.executor.stop_job(&stop(1, 1)).await;
    h.settle().await;
    assert_eq!(h.of_kind("job_rejected")[0]["reason"], "capacity");
    assert_eq!(h.of_kind("job_rejected")[0]["job"], 2);
}

/// A runtime that does not report skills gets no job with skills, even from a hub that
/// sends one: the node refuses it before fetching anything.
#[tokio::test]
async fn a_runtime_without_skills_refuses_jobs_with_skills() {
    let h = harness(Script::Complete);
    let mut command = h.start_job(1, 1);
    let sha256 = qarig_protocol::Sha256Digest::of(b"bundle");
    command.agent.definition.skills = vec![qarig_protocol::domain::SkillRef {
        name: "api-kit".into(),
        sha256,
        size: 6,
    }];
    command.agent = AgentDefSnapshot::new(
        command.agent.name.clone(),
        false,
        command.agent.definition.clone(),
    )
    .unwrap_or_else(|e| panic!("{e}"));
    command.bundles = vec![BlobRef {
        sha256,
        size: 6,
        media_type: None,
    }];
    h.send(&command).await;
    h.settle().await;
    let rejected = &h.of_kind("job_rejected")[0];
    assert_eq!(rejected["reason"], "unsupported_option");
    let detail = rejected["detail"].as_str().unwrap_or_default();
    assert!(
        detail.contains("does not run skills") && detail.contains("api-kit"),
        "{detail}"
    );
    assert_eq!(h.runtime.starts.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn secrets_are_resolved_from_the_file_and_masked() {
    let runtime = FakeRuntime {
        leak: Some("tok-123456".into()),
        ..FakeRuntime::new(Script::Complete)
    };
    let h = harness_with(runtime, |_| {});
    std::fs::write(
        h.ctx.data_dir.join(SECRETS_FILE_NAME),
        "MOBILE_TOKEN = \"tok-123456\"\n",
    )
    .unwrap_or_else(|e| panic!("{e}"));
    let mut command = h.start_job(1, 1);
    command.agent.definition.mcp.insert(
        "mobile".into(),
        SnapshotMcpServer {
            command: Some("mobile-mcp".into()),
            env: BTreeMap::from([("TOKEN".into(), "${node:MOBILE_TOKEN}".into())]),
            ..SnapshotMcpServer::default()
        },
    );
    command.agent = AgentDefSnapshot::new(
        command.agent.name.clone(),
        false,
        command.agent.definition.clone(),
    )
    .unwrap_or_else(|e| panic!("{e}"));
    h.send(&command).await;
    h.settle().await;
    let finished = h.of_kind("job_finished");
    assert_eq!(finished[0]["outcome"], "completed");
    let all = serde_json::to_string(&h.events()).unwrap_or_default();
    assert!(all.contains("the token is"));
    assert!(!all.contains("tok-123456"), "{all}");
    let dir = JobDir::for_attempt(
        &h.ctx.data_dir,
        JobId::new(1),
        AttemptNo::FIRST,
        LeaseEpoch::new(1),
    );
    let plan = std::fs::read_to_string(dir.launch_plan()).unwrap_or_default();
    assert!(plan.contains("${node:MOBILE_TOKEN}") && !plan.contains("tok-123456"));
}

#[tokio::test]
async fn a_timeout_interrupts_the_agent() {
    let h = harness(Script::Hang);
    let mut command = h.start_job(1, 1);
    command.timeout_s = Some(1);
    h.send(&command).await;
    h.settle().await;
    let finished = &h.of_kind("job_finished")[0];
    assert_eq!(finished["outcome"], "timeout");
    assert_eq!(finished["stopRequested"], true);
}

#[tokio::test]
async fn an_agent_that_exits_early_is_an_agent_error() {
    let h = harness(Script::Crash);
    h.send(&h.start_job(1, 1)).await;
    h.settle().await;
    let finished = &h.of_kind("job_finished")[0];
    assert_eq!(finished["outcome"], "agent_error");
    assert_eq!(finished["exit"]["code"], 3);
    assert!(
        finished["error"]
            .as_str()
            .is_some_and(|e| e.contains("exited"))
    );
}

#[tokio::test]
async fn unfinished_launches_are_reported_lost_after_a_crash() {
    let h = harness(Script::Complete);
    h.ctx
        .store
        .with_conn(|conn| {
            conn.execute(
                "INSERT INTO launches (lease_epoch, job, attempt, task, runtime, state, boot_id,
                                       marker, pid, process_start_time, accepted_at_ms)
                 VALUES (7, 3, 1, 'cli:1', 'codex', 'running', 'boot-0', 'm-7', 4000000, 1, 1),
                        (8, 4, 1, 'cli:1', 'codex', 'launching', 'boot-1', 'm-8', NULL, NULL, 1)",
                [],
            )
        })
        .unwrap_or_else(|e| panic!("{e}"));
    h.executor.recover().await;
    h.settle().await;
    let finished = h.of_kind("job_finished");
    assert_eq!(finished.len(), 2);
    for event in &finished {
        assert_eq!(event["outcome"], "lost");
        assert_eq!(event["exit"]["end"], "unknown");
        assert_eq!(event["treeGone"], true);
    }
    for epoch in [7, 8] {
        let row = h.ctx.store.launch(LeaseEpoch::new(epoch)).ok().flatten();
        assert_eq!(row.map(|r| r.state), Some("lost".to_owned()));
    }
    // Reported as ended until acknowledged, and never started again.
    let running = h.executor.running();
    assert_eq!(running.len(), 2);
    assert!(running.iter().all(|r| r.phase == AttemptPhase::Ended));
    let mut repeat = h.start_job(3, 7);
    repeat.attempt = AttemptNo::FIRST;
    h.send(&repeat).await;
    h.settle().await;
    assert_eq!(h.runtime.starts.load(Ordering::SeqCst), 0);
    assert_eq!(h.of_kind("job_finished").len(), 3);
}

/// An ended attempt whose process tree could not be ended keeps its resources busy (in
/// heartbeats and for new attempts) until its processes are gone.
#[tokio::test]
async fn resources_of_a_lingering_tree_stay_busy_until_it_is_gone() {
    let phone = ResourceName::new("phone");
    let h = harness_with(FakeRuntime::new(Script::Complete), |config| {
        config.resources.insert(
            ResourceName::new("phone"),
            qarig_protocol::config::ResourceDef {
                description: None,
                probe: None,
                pre_use: None,
                probe_timeout_s: 1,
                desktop: None,
            },
        );
    });
    let state = |h: &Harness| {
        crate::info::heartbeat(&h.ctx, &h.executor)
            .resources
            .into_iter()
            .find(|r| r.name.as_str() == "phone")
            .map(|r| (r.state, r.held_by))
    };
    assert_eq!(
        state(&h),
        Some((qarig_protocol::node::ResourceState::Free, None))
    );

    // A tree whose root is still running, started the way the node starts agents. This
    // test process cannot stand in for it: on Unix a tree runs while the process group
    // its root leads has members, and this process leads no group.
    let mut command = if cfg!(windows) {
        let mut command = tokio::process::Command::new("ping");
        command.args(["-n", "120", "127.0.0.1"]);
        command
    } else {
        let mut command = tokio::process::Command::new("sleep");
        command.arg("120");
        command
    };
    command
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    let tree = qarig_platform::ProcessTree::spawn(command)
        .unwrap_or_else(|e| panic!("cannot start a stand-in tree: {e}"));
    let recorded = RecordedLaunch {
        root: Some(tree.identity()),
        boot_id: "boot-1".into(),
        marker: qarig_platform::AttemptMarker::new("node", 7),
    };
    h.executor.lingering().insert(
        7,
        Lingering {
            job: JobId::new(3),
            resources: vec![phone.clone()],
            recorded: recorded.clone(),
        },
    );
    assert_eq!(
        state(&h),
        Some((
            qarig_protocol::node::ResourceState::Busy,
            Some(JobId::new(3))
        ))
    );
    assert!(h.executor.held_resources(None).contains(&phone));
    drop(tree);

    // Gone (launched in another boot): the resource is free again.
    h.executor.lingering().insert(
        7,
        Lingering {
            job: JobId::new(3),
            resources: vec![phone.clone()],
            recorded: RecordedLaunch {
                boot_id: "boot-0".into(),
                ..recorded
            },
        },
    );
    assert_eq!(
        state(&h),
        Some((qarig_protocol::node::ResourceState::Free, None))
    );
    assert!(h.executor.held_resources(None).is_empty());
}

/// A process that runs until the returned tree is dropped, started the way the node starts
/// agents.
fn stand_in_tree() -> qarig_platform::ProcessTree {
    let mut command = if cfg!(windows) {
        let mut command = tokio::process::Command::new("ping");
        command.args(["-n", "120", "127.0.0.1"]);
        command
    } else {
        let mut command = tokio::process::Command::new("sleep");
        command.arg("120");
        command
    };
    command
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    qarig_platform::ProcessTree::spawn(command)
        .unwrap_or_else(|e| panic!("cannot start a stand-in tree: {e}"))
}

/// The same after a restart of the node: what an earlier run could not end still holds the
/// device.
#[tokio::test]
async fn resources_of_a_tree_left_by_an_earlier_run_stay_busy() {
    let phone = ResourceName::new("phone");
    let h = harness(Script::Complete);
    let tree = stand_in_tree();
    let root = tree.identity();
    h.ctx
        .store
        .with_conn(|conn| {
            conn.execute(
                "INSERT INTO launches (lease_epoch, job, attempt, task, runtime, state, boot_id,
                                       marker, pid, process_start_time, accepted_at_ms,
                                       ended_at_ms, outcome, tree_gone, resources_json)
                 VALUES (7, 3, 1, 'cli:1', 'codex', 'ended', 'boot-1', 'm-7', ?1, ?2, 1, 2,
                         'completed', 0, '[\"phone\"]'),
                        (8, 4, 1, 'cli:1', 'codex', 'ended', 'boot-0', 'm-8', ?1, ?2, 1, 2,
                         'completed', 0, '[\"screen\"]')",
                params![root.pid, i64::try_from(root.start_time).unwrap_or(i64::MAX)],
            )
        })
        .unwrap_or_else(|e| panic!("{e}"));
    h.executor.recover().await;
    // Not that of an earlier boot.
    assert_eq!(h.executor.held_resources(None), vec![phone.clone()]);
    assert_eq!(h.executor.holder_of(&phone), Some(JobId::new(3)));
    assert!(h.of_kind("job_finished").is_empty(), "its end is known");
    drop(tree);
    for _ in 0..200 {
        h.executor.check_lingering();
        if h.executor.held_resources(None).is_empty() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("the resource never became free");
}

/// Commands of the hub are handled in the connection's loop: none of them waits for a disk
/// that is full, or heartbeats, acknowledgements (which make room) and stops would wait too.
#[tokio::test]
async fn commands_do_not_wait_for_a_full_disk() {
    let h = harness(Script::Hang);
    h.send(&h.start_job(1, 1)).await;
    h.wait_for_phase(1, AttemptPhase::Running).await;
    h.ctx.events.flush().await;
    let pages = |sql: &'static str| {
        h.ctx
            .store
            .with_conn(|conn| conn.query_row(sql, [], |row| row.get::<_, i64>(0)))
            .unwrap_or_else(|e| panic!("{e}"))
    };
    // No page more than there are: larger rows do not fit.
    let limit = pages("PRAGMA page_count");
    h.ctx
        .store
        .with_conn(|conn| conn.execute_batch(&format!("PRAGMA max_page_count = {limit}")))
        .unwrap_or_else(|e| panic!("{e}"));
    // Nor smaller ones, once the last page is full.
    let filler = h.executor.notice(NoticeLevel::Info, "x", "", None);
    while h.ctx.store.append(vec![filler.clone()]).is_ok() {}
    let large = "z".repeat(64 * 1024);
    let queued = h.executor.notice(NoticeLevel::Info, "large", &large, None);
    h.ctx.events.push(queued).await;
    tokio::time::sleep(Duration::from_millis(300)).await;

    let soon = Duration::from_secs(5);
    let two = LeaseEpoch::new(2);
    h.executor.closed.store(true, Ordering::Relaxed);
    tokio::time::timeout(soon, h.send(&h.start_job(2, 2)))
        .await
        .unwrap_or_else(|_| panic!("start_job waits for the disk"));
    // Sent again after a new connection. The node could run it now, but the hub is about to
    // hear that it was rejected.
    h.executor.closed.store(false, Ordering::Relaxed);
    h.send(&h.start_job(2, 2)).await;
    assert!(!h.executor.is_active(two));
    let message = JobMessage {
        job: JobId::new(1),
        attempt: AttemptNo::FIRST,
        lease_epoch: LeaseEpoch::new(1),
        message: MessageId::new_random(),
        question: None,
        text: "hello".into(),
    };
    assert!(h.executor.message(message).is_err());
    assert!(h.of_kind("job_rejected").is_empty());

    // With room again the rejection is reported, once.
    h.ctx
        .store
        .with_conn(|conn| conn.execute_batch("PRAGMA max_page_count = 1000000"))
        .unwrap_or_else(|e| panic!("{e}"));
    for _ in 0..200 {
        if !h.of_kind("job_rejected").is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let rejected = h.of_kind("job_rejected");
    assert_eq!(rejected.len(), 1);
    assert_eq!(rejected[0]["leaseEpoch"], 2);
    // Committed, but the hub may not have read it when it sends the job once more.
    h.send(&h.start_job(2, 2)).await;
    assert!(!h.executor.is_active(two));
    assert_eq!(h.of_kind("job_rejected").len(), 1);
    let position = h.ctx.store.position().unwrap_or_else(|e| panic!("{e}"));
    let seq = position.highest_seq.map_or(0, |seq| seq.get());
    h.executor.on_ack(seq);
    assert!(h.executor.rejecting().is_empty());
    h.executor.shutdown();
}

/// The quota is read every ten minutes while nothing runs, not while an attempt does (its
/// session reports it), and after every attempt; the hub hears of it at once.
#[tokio::test]
async fn the_quota_is_read_while_idle_and_after_attempts() {
    let half_an_hour = Duration::from_secs(31 * 60);
    let reads = |h: &Harness| h.runtime.quota_reads.load(Ordering::SeqCst);
    let watch = |h: &Harness| {
        let (ctx, executor) = (h.ctx.clone(), h.executor.clone());
        // Nothing asks it to stop.
        let (_, mut stop) = tokio::sync::watch::channel(false);
        tokio::spawn(async move { crate::quota::keep_fresh(&ctx, &executor, &mut stop).await })
    };

    let busy = harness(Script::Hang);
    busy.ctx.detect_runtimes().await;
    busy.send(&busy.start_job(1, 1)).await;
    let idle = harness(Script::Complete);
    idle.ctx.detect_runtimes().await;
    tokio::time::pause();
    let watches = [watch(&busy), watch(&idle)];
    tokio::time::sleep(half_an_hour).await;
    assert_eq!((reads(&busy), reads(&idle)), (0, 3));
    let news = tokio::time::timeout(Duration::from_millis(1), idle.ctx.heartbeat_due.notified());
    assert!(news.await.is_ok());
    let windows = idle.ctx.rate_limits();
    assert_eq!(windows.len(), 1);
    assert_eq!(windows[0].used_percent, Some(5.0));

    tokio::time::resume();
    idle.send(&idle.start_job(1, 1)).await;
    idle.settle().await;
    let deadline = Instant::now() + Duration::from_secs(10);
    while reads(&idle) < 4 && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(reads(&idle), 4);
    for watch in watches {
        watch.abort();
    }
}

/// A node that stops lets a reading of the quota end, since it runs the agent's program,
/// but does not wait for one that hangs.
#[tokio::test]
async fn stopping_lets_a_quota_reading_end() {
    for (takes, done) in [(1, 1), (60, 0)] {
        let mut runtime = FakeRuntime::new(Script::Complete);
        runtime.quota_takes = Duration::from_secs(takes);
        let h = harness_with(runtime, |_| {});
        h.ctx.detect_runtimes().await;
        tokio::time::pause();
        let (stop, mut stopped) = tokio::sync::watch::channel(false);
        let ctx = h.ctx.clone();
        let reading =
            tokio::spawn(
                async move { crate::quota::refresh_unless_stopped(&ctx, &mut stopped).await },
            );
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(h.runtime.quota_reads.load(Ordering::SeqCst), 1);
        stop.send_replace(true);
        let asked = tokio::time::Instant::now();
        assert_eq!(reading.await.ok(), Some(false));
        assert!(asked.elapsed() < Duration::from_secs(10));
        assert_eq!(h.runtime.quota_done.load(Ordering::SeqCst), done);
        tokio::time::resume();
    }
}
