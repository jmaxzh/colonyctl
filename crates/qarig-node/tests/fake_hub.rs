//! The node program against a scripted fake hub: a WebSocket server on
//! `127.0.0.1:0` that speaks the hub's side of `docs/protocol.md` frame by frame, as each
//! test tells it, plus a minimal blob endpoint (uploads, and downloads of the blobs a
//! test serves). The runtime is a test double; no process is started.

use std::collections::{BTreeMap, HashMap};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use axum::Router;
use axum::body::Bytes;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Path as UrlPath, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, put};
use futures_util::{SinkExt, StreamExt};
use qarig_node::{Node, NodeError, NodeHandle, NodeOptions};
use qarig_platform::PlatformError;
use qarig_protocol::config::{McpCommandRule, NodeConfig};
use qarig_protocol::domain::{
    AgentDefSnapshot, Permissions, ResolvedAgentDef, RuntimeId, SkillRef, SnapshotRequirements,
    VerdictMode, WorkspaceSpec,
};
use qarig_protocol::ids::{
    AgentName, ArtifactName, AttemptNo, InstanceId, JobId, LeaseEpoch, MessageId, NodeName, Seq,
    SessionId, TaskId,
};
use qarig_protocol::node::auth::{
    AuthRole, AuthTranscript, BlobToken, NodeAuthKey, NodeToken, Nonce,
};
use qarig_protocol::node::blob::{BlobRef, BlobState, BlobStatus};
use qarig_protocol::node::{
    Ack, ArtifactKind, Authenticate, Challenge, ExitInfo, Hello, HubFrame, JobMessage,
    PROTOCOL_VERSION, ProcessEnd, ProcessIdentity, ProtocolVersion, RejectCode, Rejected,
    RuntimeCapabilities, StartJob, StopJob, StopReason, Welcome,
};
use qarig_protocol::steps::StepPayload;
use qarig_protocol::{Sha256Digest, Timestamp};
use qarig_runtimes::io::VerdictOutcome;
use qarig_runtimes::{
    AgentRequest, AgentSession, Artifact, Decision, JobDir, JobSpec, LaunchPlan, LoginState,
    QuotaSnapshot, Runtime, RuntimeError, RuntimeInfo, RuntimeRegistry, SessionEvent, SessionExit,
    SessionIo, SessionRef, TranscriptUsage, TurnEnd, TurnStatus,
};
use serde_json::Value;
use tokio::sync::{Notify, mpsc};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

/// How long a test waits for the node to do something.
const WAIT: Duration = Duration::from_secs(15);

// ---------------------------------------------------------------------------------------
// The fake hub

#[derive(Default)]
struct Blobs {
    data: HashMap<String, Vec<u8>>,
    complete: HashMap<String, bool>,
    /// Blobs the hub serves for download (skill bundles), by digest.
    served: HashMap<String, Vec<u8>>,
    /// How many downloads were answered.
    downloads: usize,
    /// How many uploads fail before one works.
    failing_uploads: usize,
    /// How many uploads failed.
    failed_uploads: usize,
}

struct Shared {
    connections: mpsc::UnboundedSender<HubConn>,
    blob_token: BlobToken,
    blobs: Mutex<Blobs>,
}

/// One WebSocket connection as the hub sees it.
struct HubConn {
    incoming: mpsc::UnboundedReceiver<Value>,
    outgoing: mpsc::UnboundedSender<Option<String>>,
}

struct FakeHub {
    addr: SocketAddr,
    connections: mpsc::UnboundedReceiver<HubConn>,
    shared: Arc<Shared>,
    instance: InstanceId,
    /// The version the hub announces in `challenge`.
    version: ProtocolVersion,
}

impl FakeHub {
    async fn start() -> TestResult<Self> {
        let (connections_tx, connections) = mpsc::unbounded_channel();
        let shared = Arc::new(Shared {
            connections: connections_tx,
            blob_token: BlobToken::random(),
            blobs: Mutex::new(Blobs::default()),
        });
        let app = Router::new()
            .route("/v1/node", get(ws_handler))
            .route("/v1/blobs/{sha}/status", get(blob_status))
            .route("/v1/blobs/{sha}", put(blob_put).get(blob_get))
            .with_state(shared.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        Ok(Self {
            addr,
            connections,
            shared,
            instance: InstanceId::new_random(),
            version: PROTOCOL_VERSION,
        })
    }

    fn url(&self) -> String {
        format!("ws://{}/v1/node", self.addr)
    }

    /// The node's next connection.
    async fn connection(&mut self) -> HubConn {
        tokio::time::timeout(WAIT, self.connections.recv())
            .await
            .ok()
            .flatten()
            .unwrap_or_else(|| panic!("the node did not connect"))
    }

    /// A full handshake with correct proofs; `welcome` may adjust the answer.
    async fn accept(
        &self,
        conn: &mut HubConn,
        key: &NodeAuthKey,
        welcome: impl FnOnce(&Authenticate, &mut Welcome),
    ) -> (Hello, Authenticate) {
        let hello: Hello = conn.expect("hello").await;
        let hub_nonce = Nonce::random();
        let transcript = transcript(&hello, hub_nonce, self.instance, self.version);
        let hub_proof = transcript
            .prove(key, AuthRole::Hub)
            .unwrap_or_else(|e| panic!("{e}"));
        conn.send(&HubFrame::Challenge(Challenge {
            protocol: self.version,
            hub_instance: self.instance,
            hub_nonce,
            hub_proof,
        }));
        let authenticate: Authenticate = conn.expect("authenticate").await;
        assert!(
            transcript
                .verify(key, AuthRole::Node, &authenticate.node_proof)
                .is_ok(),
            "the node's proof is wrong"
        );
        let mut answer = Welcome {
            node: NodeName::new("local"),
            protocol: ProtocolVersion::negotiate(self.version, hello.protocol),
            last_acked_seq: authenticate.acked_seq,
            accepts_new_work: true,
            paused_reason: None,
            heartbeat_interval_s: 1,
            hub_time: Timestamp::now(),
            blob_token: self.shared.blob_token,
            account_hmac_key: None,
        };
        welcome(&authenticate, &mut answer);
        conn.send(&HubFrame::Welcome(answer));
        (hello, authenticate)
    }
}

fn transcript(
    hello: &Hello,
    hub_nonce: Nonce,
    hub_instance: InstanceId,
    hub_version: ProtocolVersion,
) -> AuthTranscript {
    AuthTranscript {
        token_id: hello.token_id.clone(),
        node_version: hello.protocol,
        hub_version,
        node_nonce: hello.node_nonce,
        hub_nonce,
        node_instance: hello.node_instance,
        hub_instance,
        boot_id: hello.boot_id.clone(),
        stream_id: hello.stream_id,
        generation: hello.generation,
    }
}

impl HubConn {
    fn send(&self, frame: &HubFrame) {
        let text = serde_json::to_string(frame).unwrap_or_else(|e| panic!("{e}"));
        let _ = self.outgoing.send(Some(text));
    }

    fn send_value(&self, value: &Value) {
        let _ = self.outgoing.send(Some(value.to_string()));
    }

    fn close(&self) {
        let _ = self.outgoing.send(None);
    }

    /// The next frame, or `None` when the node closed the connection.
    async fn next(&mut self) -> Option<Value> {
        tokio::time::timeout(WAIT, self.incoming.recv())
            .await
            .unwrap_or_else(|_| panic!("no frame from the node in time"))
    }

    /// The next frame of type `kind`, skipping heartbeats and other latest-only frames.
    async fn expect<T: serde::de::DeserializeOwned>(&mut self, kind: &str) -> T {
        loop {
            let frame = self
                .next()
                .await
                .unwrap_or_else(|| panic!("the node closed the connection, expected `{kind}`"));
            if frame["type"] == kind {
                return serde_json::from_value(frame).unwrap_or_else(|e| panic!("{e}"));
            }
            assert!(
                ["heartbeat", "node_info", "event_batch", "probe_result"]
                    .contains(&frame["type"].as_str().unwrap_or_default()),
                "unexpected frame while waiting for `{kind}`: {frame}"
            );
        }
    }

    /// Events from `event_batch` frames until `done` holds for the events seen so far.
    async fn events_until(&mut self, done: impl Fn(&[Value]) -> bool) -> Vec<Value> {
        let mut events = Vec::new();
        while !done(&events) {
            let frame = self
                .next()
                .await
                .unwrap_or_else(|| panic!("the node closed the connection; events: {events:?}"));
            if frame["type"] == "event_batch" {
                let batch = frame["events"].as_array().cloned().unwrap_or_default();
                assert!(batch.len() <= 128);
                events.extend(batch);
            }
        }
        events
    }

    /// The next heartbeat.
    async fn heartbeat(&mut self) -> Value {
        self.expect::<Value>("heartbeat").await
    }
}

fn has_kind(events: &[Value], kind: &str) -> bool {
    events.iter().any(|e| e["event"]["kind"] == kind)
}

fn count_kind(events: &[Value], kind: &str) -> usize {
    events.iter().filter(|e| e["event"]["kind"] == kind).count()
}

fn max_seq(events: &[Value]) -> u64 {
    events
        .iter()
        .filter_map(|e| e["seq"].as_u64())
        .max()
        .unwrap_or_default()
}

async fn ws_handler(ws: WebSocketUpgrade, State(shared): State<Arc<Shared>>) -> Response {
    ws.on_upgrade(move |socket| serve_socket(socket, shared))
}

async fn serve_socket(socket: WebSocket, shared: Arc<Shared>) {
    let (mut sink, mut stream) = socket.split();
    let (incoming_tx, incoming) = mpsc::unbounded_channel();
    let (outgoing, mut outgoing_rx) = mpsc::unbounded_channel::<Option<String>>();
    let _ = shared.connections.send(HubConn { incoming, outgoing });
    let writer = tokio::spawn(async move {
        while let Some(message) = outgoing_rx.recv().await {
            match message {
                Some(text) => {
                    if sink.send(Message::Text(text.into())).await.is_err() {
                        break;
                    }
                }
                None => {
                    let _ = sink.close().await;
                    break;
                }
            }
        }
    });
    while let Some(Ok(message)) = stream.next().await {
        match message {
            Message::Text(text) => {
                let value: Value = serde_json::from_str(text.as_str()).unwrap_or(Value::Null);
                let _ = incoming_tx.send(value);
            }
            Message::Close(_) => break,
            _ => {}
        }
    }
    writer.abort();
}

fn authorized(shared: &Shared, headers: &HeaderMap) -> bool {
    headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v == format!("Bearer {}", shared.blob_token.to_hex()))
}

fn status_of(blobs: &Blobs, sha: &str, size: Option<u64>) -> BlobStatus {
    let received = blobs.data.get(sha).map_or(0, |d| d.len() as u64);
    let complete = blobs.complete.get(sha).copied().unwrap_or(false);
    BlobStatus {
        sha256: sha.parse().unwrap_or_else(|_| Sha256Digest::of(b"")),
        state: if complete {
            BlobState::Complete
        } else if received > 0 {
            BlobState::Partial
        } else {
            BlobState::Missing
        },
        received,
        size,
    }
}

async fn blob_status(
    State(shared): State<Arc<Shared>>,
    UrlPath(sha): UrlPath<String>,
    headers: HeaderMap,
) -> Response {
    if !authorized(&shared, &headers) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let blobs = shared.blobs.lock().unwrap_or_else(|e| e.into_inner());
    axum::Json(status_of(&blobs, &sha, None)).into_response()
}

async fn blob_put(
    State(shared): State<Arc<Shared>>,
    UrlPath(sha): UrlPath<String>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if !authorized(&shared, &headers) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    for key in ["job", "attempt", "leaseEpoch", "offset", "size"] {
        if !query.contains_key(key) {
            return StatusCode::BAD_REQUEST.into_response();
        }
    }
    let offset: u64 = query["offset"].parse().unwrap_or(u64::MAX);
    let size: u64 = query["size"].parse().unwrap_or_default();
    let mut blobs = shared.blobs.lock().unwrap_or_else(|e| e.into_inner());
    if blobs.failing_uploads > 0 {
        blobs.failing_uploads -= 1;
        blobs.failed_uploads += 1;
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    }
    let data = blobs.data.entry(sha.clone()).or_default();
    if offset != data.len() as u64 {
        return StatusCode::CONFLICT.into_response();
    }
    data.extend_from_slice(&body);
    if data.len() as u64 == size {
        let ok = Sha256Digest::of(&data[..]).to_hex() == sha;
        blobs.complete.insert(sha.clone(), ok);
    }
    axum::Json(status_of(&blobs, &sha, Some(size))).into_response()
}

async fn blob_get(
    State(shared): State<Arc<Shared>>,
    UrlPath(sha): UrlPath<String>,
    headers: HeaderMap,
) -> Response {
    if !authorized(&shared, &headers) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let mut blobs = shared.blobs.lock().unwrap_or_else(|e| e.into_inner());
    match blobs.served.get(&sha).cloned() {
        Some(bytes) => {
            blobs.downloads += 1;
            bytes.into_response()
        }
        None => (
            StatusCode::NOT_FOUND,
            axum::Json(
                serde_json::json!({"code": "not_found", "message": "no such blob", "status": null}),
            ),
        )
            .into_response(),
    }
}

/// A skill bundle as the hub packs it: a ustar archive of regular files.
fn bundle(files: &[(&str, &[u8])]) -> Vec<u8> {
    let octal = |field: &mut [u8], value: u64| {
        let digits = field.len() - 1;
        let text = format!("{value:0digits$o}");
        field[..digits].copy_from_slice(&text.as_bytes()[text.len() - digits..]);
        field[digits] = 0;
    };
    let mut out = Vec::new();
    for (path, data) in files {
        let mut header = [0u8; 512];
        header[..path.len()].copy_from_slice(path.as_bytes());
        octal(&mut header[100..108], 0o644);
        octal(&mut header[108..116], 0);
        octal(&mut header[116..124], 0);
        octal(&mut header[124..136], data.len() as u64);
        octal(&mut header[136..148], 0);
        header[156] = b'0';
        header[257..263].copy_from_slice(b"ustar\0");
        header[263..265].copy_from_slice(b"00");
        header[148..156].copy_from_slice(b"        ");
        let sum: u64 = header.iter().map(|&b| u64::from(b)).sum();
        octal(&mut header[148..155], sum);
        header[155] = b' ';
        out.extend_from_slice(&header);
        out.extend_from_slice(data);
        out.resize(out.len().div_ceil(512) * 512, 0);
    }
    out.extend_from_slice(&[0u8; 1024]);
    out
}

// ---------------------------------------------------------------------------------------
// A runtime test double

#[derive(Clone, Copy, PartialEq, Eq)]
enum Script {
    Complete,
    Hang,
}

struct FakeRuntime {
    script: Script,
    gate: Option<Arc<Notify>>,
    starts: AtomicUsize,
}

struct FakeSession {
    io: SessionIo,
    script: Script,
    session: SessionRef,
}

#[async_trait]
impl Runtime for FakeRuntime {
    fn id(&self) -> RuntimeId {
        RuntimeId::Codex
    }

    fn capabilities(&self) -> RuntimeCapabilities {
        RuntimeCapabilities {
            skills: true,
            telemetry: false,
            structured_verdict: true,
        }
    }

    async fn detect(&self) -> RuntimeInfo {
        RuntimeInfo {
            installed: true,
            version: Some("0.0.1".into()),
            login: LoginState::LoggedIn,
            ..RuntimeInfo::not_installed(self.id())
        }
    }

    async fn quota(&self) -> Option<QuotaSnapshot> {
        None
    }

    async fn prepare(&self, job: &JobSpec, dir: &JobDir) -> Result<LaunchPlan, RuntimeError> {
        if let Some(gate) = &self.gate {
            gate.notified().await;
        }
        // Like Codex: the node has unpacked every skill before this.
        for skill in &job.definition().skills {
            let file = dir.skill_dir(&skill.name).map(|d| d.join("SKILL.md"));
            if !file.is_some_and(|f| f.is_file()) {
                return Err(RuntimeError::InvalidPlan(format!(
                    "skill `{}` is not unpacked",
                    skill.name
                )));
            }
        }
        Ok(LaunchPlan {
            runtime: self.id(),
            program: PathBuf::from("fake-agent"),
            args: vec![],
            env: job.base_env().into_iter().collect(),
            mcp_env: BTreeMap::new(),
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
        let job_dir: PathBuf = serde_json::from_value(plan.session["jobDir"].clone())
            .map_err(|e| RuntimeError::InvalidPlan(e.to_string()))?;
        Ok(Box::new(FakeSession {
            io,
            script: self.script,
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

    /// `rollout.jsonl` in the job directory, once a test wrote it.
    async fn collect(&self, session: &SessionRef) -> Result<Vec<Artifact>, RuntimeError> {
        let path = session.job_dir.join(ROLLOUT_FILE_NAME);
        Ok(if path.is_file() {
            vec![Artifact {
                kind: ArtifactKind::Transcript,
                name: ArtifactName::new(ROLLOUT_FILE_NAME),
                path,
                media_type: Some("application/x-ndjson".into()),
            }]
        } else {
            Vec::new()
        })
    }

    fn transcript_usage(
        &self,
        session: &SessionRef,
        _artifact: &Artifact,
        bytes: &[u8],
    ) -> Option<TranscriptUsage> {
        Some(qarig_runtimes::codex::rollout_usage(
            bytes,
            Some(&session.session_id),
        ))
    }
}

/// The transcript the fake runtime collects, when a test writes it into the job directory.
const ROLLOUT_FILE_NAME: &str = "rollout.jsonl";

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
        if self.script == Script::Hang {
            return Ok(());
        }
        let span = self
            .io
            .archive
            .append(qarig_runtimes::Direction::Recv, br#"{"done":true}"#)?;
        self.io
            .events
            .step(
                Some(span),
                "fake/1",
                StepPayload::Message {
                    markdown: "done".into(),
                },
            )
            .await?;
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

// ---------------------------------------------------------------------------------------
// Node setup

struct Setup {
    dir: tempfile::TempDir,
    token: NodeToken,
    /// Whether the node is started as the hub's own (`NodeOptions::hubs_own`).
    hubs_own: bool,
    runtime: Arc<FakeRuntime>,
    /// `[policy] mcp_commands`.
    mcp_commands: Vec<McpCommandRule>,
    /// Instead of the node's own hour.
    cleanup_interval: Option<Duration>,
}

impl Setup {
    fn new(script: Script, gate: Option<Arc<Notify>>) -> TestResult<Self> {
        let dir = tempfile::Builder::new().prefix("cn").tempdir()?;
        std::fs::create_dir_all(dir.path().join("work"))?;
        Ok(Self {
            dir,
            token: NodeToken::generate(),
            hubs_own: false,
            runtime: Arc::new(FakeRuntime {
                script,
                gate,
                starts: AtomicUsize::new(0),
            }),
            mcp_commands: Vec::new(),
            cleanup_interval: None,
        })
    }

    fn key(&self) -> NodeAuthKey {
        self.token.auth_key()
    }

    fn node_dir(&self) -> PathBuf {
        self.dir.path().join("home").join("node")
    }

    fn work(&self) -> PathBuf {
        self.dir.path().join("work")
    }

    async fn start(&self, hub: &FakeHub) -> Result<NodeHandle, NodeError> {
        let mut config = NodeConfig::default();
        config.policy.allowed_runtimes = vec![RuntimeId::Codex];
        config.policy.max_permissions = Permissions::WorkspaceWrite;
        config.policy.workspace_roots = vec![self.work()];
        config.policy.mcp_commands = self.mcp_commands.clone();
        config.node.min_free_disk_bytes = 0;
        let mut runtimes = RuntimeRegistry::new();
        runtimes.register(self.runtime.clone());
        let mut options = NodeOptions::new(
            self.node_dir(),
            hub.url(),
            self.token.clone(),
            config,
            runtimes,
        );
        // Not of the machine the test runs on.
        options.screen_lock = qarig_node::ScreenLock::new(|| Some(false));
        options.hubs_own = self.hubs_own;
        if let Some(interval) = self.cleanup_interval {
            options.cleanup_interval = interval;
        }
        Node::start(options).await
    }

    fn start_job(&self, job: u64, epoch: u64) -> Value {
        start_job(&self.work(), job, epoch, &[])
    }

    /// A `start_job` whose agent has skill `name` packed as `bundle`.
    fn start_job_with_skill(&self, job: u64, epoch: u64, name: &str, bundle: &[u8]) -> Value {
        start_job(&self.work(), job, epoch, &[(name, bundle)])
    }
}

fn start_job(work: &Path, job: u64, epoch: u64, skills: &[(&str, &[u8])]) -> Value {
    let skill_refs: Vec<SkillRef> = skills
        .iter()
        .map(|(name, bundle)| SkillRef {
            name: (*name).to_owned(),
            sha256: Sha256Digest::of(bundle),
            size: bundle.len() as u64,
        })
        .collect();
    let bundles = skill_refs
        .iter()
        .map(|skill| BlobRef {
            sha256: skill.sha256,
            size: skill.size,
            media_type: Some("application/x-tar".into()),
        })
        .collect();
    let definition = ResolvedAgentDef {
        runtime: RuntimeId::Codex,
        model: None,
        effort: None,
        instructions: None,
        skills: skill_refs,
        mcp: BTreeMap::new(),
        permissions: Permissions::WorkspaceWrite,
        requires: SnapshotRequirements::default(),
        verdict: VerdictMode::Structured,
        user_plugins: false,
    };
    let command = StartJob {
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
        bundles,
        resources: vec![],
        timeout_s: None,
        question_wait_s: None,
        continues: None,
        code: None,
        files: vec![],
    };
    let mut value = serde_json::to_value(command).unwrap_or_default();
    value["type"] = "start_job".into();
    value
}

fn stop_job(job: u64, epoch: u64) -> HubFrame {
    HubFrame::StopJob(StopJob {
        job: JobId::new(job),
        attempt: AttemptNo::FIRST,
        lease_epoch: LeaseEpoch::new(epoch),
        reason: StopReason::Requested,
        grace_s: 5,
    })
}

fn ack(hello: &Hello, upto: u64) -> HubFrame {
    HubFrame::Ack(Ack {
        stream_id: hello.stream_id,
        generation: hello.generation,
        upto_seq: Seq::new(upto),
    })
}

// ---------------------------------------------------------------------------------------
// Tests

#[tokio::test]
async fn handshake_run_and_acknowledge() -> TestResult {
    let mut hub = FakeHub::start().await?;
    let setup = Setup::new(Script::Complete, None)?;
    let node = setup.start(&hub).await?;
    let mut conn = hub.connection().await;
    let (hello, authenticate) = hub.accept(&mut conn, &setup.key(), |_, _| {}).await;
    assert_eq!(hello.token_id, *setup.token.id());
    assert_eq!(hello.generation.get(), 1);
    assert_eq!(authenticate.highest_seq, None);
    assert_eq!(authenticate.acked_seq, None);
    assert!(authenticate.running.is_empty());
    assert_eq!(authenticate.info.max_parallel, 1);
    assert_eq!(authenticate.info.runtimes.len(), 1);
    // What the runtime says it can do reaches the hub with it (protocol 1.1).
    assert_eq!(
        authenticate.info.runtimes[0].capabilities,
        Some(RuntimeCapabilities {
            skills: true,
            telemetry: false,
            structured_verdict: true,
        })
    );

    conn.send_value(&setup.start_job(1, 1));
    let events = conn.events_until(|e| has_kind(e, "job_finished")).await;
    for kind in [
        "job_accepted",
        "job_started",
        "step",
        "turn_ended",
        "job_finished",
    ] {
        assert_eq!(count_kind(&events, kind), 1, "{kind}: {events:?}");
    }
    let finished = events
        .iter()
        .find(|e| e["event"]["kind"] == "job_finished")
        .map(|e| e["event"].clone())
        .unwrap_or_default();
    assert_eq!(finished["outcome"], "completed");
    assert_eq!(finished["verdict"]["verdict"], "passed");
    for event in &events {
        assert_eq!(event["bootId"], hello.boot_id.as_str());
    }

    // Reported until acknowledged.
    let heartbeat = conn.heartbeat().await;
    assert_eq!(heartbeat["running"][0]["phase"], "ended");
    conn.send(&ack(&hello, max_seq(&events)));
    let mut cleared = false;
    for _ in 0..5 {
        let heartbeat = conn.heartbeat().await;
        if heartbeat["running"].as_array().is_some_and(Vec::is_empty) {
            assert_eq!(heartbeat["outbox"]["pendingEvents"], 0);
            cleared = true;
            break;
        }
    }
    assert!(cleared, "the attempt was still reported after the ack");
    node.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn a_forged_hub_proof_gets_no_answer() -> TestResult {
    let mut hub = FakeHub::start().await?;
    let setup = Setup::new(Script::Complete, None)?;
    let node = setup.start(&hub).await?;
    let mut conn = hub.connection().await;
    let hello: Hello = conn.expect("hello").await;
    // A party without K: a proof over the right transcript with another key.
    let forged = transcript(&hello, Nonce::random(), hub.instance, hub.version)
        .prove(&NodeAuthKey::from_bytes([7; 32]), AuthRole::Hub)?;
    conn.send(&HubFrame::Challenge(Challenge {
        protocol: PROTOCOL_VERSION,
        hub_instance: hub.instance,
        hub_nonce: Nonce::random(),
        hub_proof: forged,
    }));
    assert_eq!(conn.next().await, None, "the node answered a forged proof");
    let closed = tokio::time::Instant::now();

    // It reconnects after at least the minimum delay, with the same stream.
    let mut conn = hub.connection().await;
    assert!(closed.elapsed() >= Duration::from_millis(4500));
    let (again, _) = hub.accept(&mut conn, &setup.key(), |_, _| {}).await;
    assert_eq!(again.stream_id, hello.stream_id);
    assert_eq!(again.generation, hello.generation);
    node.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn an_unauthenticated_rejection_changes_nothing() -> TestResult {
    let mut hub = FakeHub::start().await?;
    let setup = Setup::new(Script::Complete, None)?;
    let node = setup.start(&hub).await?;
    let mut conn = hub.connection().await;
    let hello: Hello = conn.expect("hello").await;
    conn.send(&HubFrame::Rejected(Rejected {
        code: RejectCode::StaleStream,
        message: "not really".into(),
        retry_after_s: None,
    }));
    let started = tokio::time::Instant::now();
    let mut conn = hub.connection().await;
    assert!(started.elapsed() >= Duration::from_millis(4500));
    let (again, _) = hub.accept(&mut conn, &setup.key(), |_, _| {}).await;
    assert_eq!(again.stream_id, hello.stream_id, "the stream was switched");
    node.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn acks_with_gaps_and_reconnects() -> TestResult {
    let mut hub = FakeHub::start().await?;
    let setup = Setup::new(Script::Complete, None)?;
    let node = setup.start(&hub).await?;
    let mut conn = hub.connection().await;
    let (hello, _) = hub.accept(&mut conn, &setup.key(), |_, _| {}).await;
    conn.send_value(&setup.start_job(1, 1));
    let events = conn.events_until(|e| has_kind(e, "job_finished")).await;
    let highest = max_seq(&events);
    assert_eq!(highest, 5);
    // Lifecycle events overtake output, so the hub has 1, 2, 5 first; it acknowledges below
    // the gap. An ack for another generation is ignored.
    conn.send(&HubFrame::Ack(Ack {
        stream_id: hello.stream_id,
        generation: qarig_protocol::ids::Generation::new(99),
        upto_seq: Seq::new(5),
    }));
    conn.send(&ack(&hello, 2));
    conn.heartbeat().await;
    conn.heartbeat().await;
    conn.close();

    let mut conn = hub.connection().await;
    let (again, authenticate) = hub
        .accept(&mut conn, &setup.key(), |_, welcome| {
            // This hub has committed up to 3 since.
            welcome.last_acked_seq = Some(Seq::new(3));
        })
        .await;
    assert_eq!(again.stream_id, hello.stream_id);
    assert_eq!(authenticate.acked_seq, Some(Seq::new(2)));
    assert_eq!(authenticate.highest_seq, Some(Seq::new(highest)));
    assert_eq!(authenticate.running.len(), 1);
    let resent = conn.events_until(|e| e.len() >= 2).await;
    let mut seqs: Vec<u64> = resent.iter().filter_map(|e| e["seq"].as_u64()).collect();
    seqs.sort_unstable();
    assert_eq!(seqs, vec![4, 5], "only what follows lastAckedSeq is resent");
    conn.send(&ack(&hello, 5));
    conn.heartbeat().await;
    conn.heartbeat().await;
    node.shutdown().await?;

    // The position survives a restart; the generation goes up.
    let node = setup.start(&hub).await?;
    let mut conn = hub.connection().await;
    let (restarted, authenticate) = hub.accept(&mut conn, &setup.key(), |_, _| {}).await;
    assert_eq!(restarted.stream_id, hello.stream_id);
    assert_eq!(restarted.generation.get(), 2);
    assert_eq!(authenticate.acked_seq, Some(Seq::new(5)));
    assert!(authenticate.running.is_empty());
    assert_eq!(authenticate.highest_lease_epoch, Some(LeaseEpoch::new(1)));
    assert_eq!(authenticate.highest_job_id, Some(JobId::new(1)));
    node.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn a_stale_stream_moves_unsent_events_to_a_new_stream() -> TestResult {
    let mut hub = FakeHub::start().await?;
    let setup = Setup::new(Script::Complete, None)?;
    let node = setup.start(&hub).await?;
    let mut conn = hub.connection().await;
    let (hello, _) = hub.accept(&mut conn, &setup.key(), |_, _| {}).await;
    conn.send_value(&setup.start_job(1, 1));
    conn.events_until(|e| has_kind(e, "job_finished")).await;
    conn.send(&ack(&hello, 2));
    conn.heartbeat().await;
    conn.close();

    // The next hub says the outbox was restored: rejected after authentication.
    let mut conn = hub.connection().await;
    let hello2: Hello = conn.expect("hello").await;
    let nonce = Nonce::random();
    let t = transcript(&hello2, nonce, hub.instance, hub.version);
    conn.send(&HubFrame::Challenge(Challenge {
        protocol: PROTOCOL_VERSION,
        hub_instance: hub.instance,
        hub_nonce: nonce,
        hub_proof: t.prove(&setup.key(), AuthRole::Hub)?,
    }));
    let _: Authenticate = conn.expect("authenticate").await;
    conn.send(&HubFrame::Rejected(Rejected {
        code: RejectCode::StaleStream,
        message: "restored outbox".into(),
        retry_after_s: Some(5),
    }));

    let mut conn = hub.connection().await;
    let (moved, authenticate) = hub.accept(&mut conn, &setup.key(), |_, _| {}).await;
    assert_ne!(moved.stream_id, hello.stream_id);
    assert_eq!(moved.generation.get(), 1);
    assert_eq!(authenticate.highest_seq, Some(Seq::new(3)));
    assert_eq!(authenticate.acked_seq, None);
    let events = conn.events_until(|e| e.len() >= 3).await;
    for event in &events {
        assert_eq!(event["movedFrom"]["streamId"], hello.stream_id.to_string());
        assert!(event["movedFrom"]["seq"].as_u64().is_some_and(|s| s > 2));
    }
    node.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn a_repeated_start_job_never_runs_twice() -> TestResult {
    let mut hub = FakeHub::start().await?;
    let setup = Setup::new(Script::Hang, None)?;
    let node = setup.start(&hub).await?;
    let mut conn = hub.connection().await;
    hub.accept(&mut conn, &setup.key(), |_, _| {}).await;
    conn.send_value(&setup.start_job(1, 1));
    let mut events = conn.events_until(|e| has_kind(e, "job_started")).await;
    conn.send_value(&setup.start_job(1, 1));
    let heartbeat = conn.heartbeat().await;
    assert_eq!(heartbeat["running"][0]["phase"], "running");
    conn.send(&stop_job(1, 1));
    events.extend(conn.events_until(|e| has_kind(e, "job_finished")).await);
    conn.send_value(&setup.start_job(1, 1));
    events.extend(conn.events_until(|e| has_kind(e, "job_finished")).await);
    assert_eq!(count_kind(&events, "job_accepted"), 1);
    assert_eq!(count_kind(&events, "job_finished"), 2);
    let finished: Vec<&Value> = events
        .iter()
        .filter(|e| e["event"]["kind"] == "job_finished")
        .collect();
    assert_ne!(finished[0]["seq"], finished[1]["seq"]);
    assert_eq!(finished[0]["event"], finished[1]["event"]);
    assert_eq!(finished[0]["event"]["outcome"], "stopped");
    assert_eq!(setup.runtime.starts.load(Ordering::SeqCst), 1);
    node.shutdown().await?;
    Ok(())
}

/// The hub never sends a message twice; should it come twice all the same, the agent gets it
/// once. One for an attempt that does not run fails.
#[tokio::test]
async fn a_message_is_taken_once() -> TestResult {
    let mut hub = FakeHub::start().await?;
    let setup = Setup::new(Script::Hang, None)?;
    let node = setup.start(&hub).await?;
    let mut conn = hub.connection().await;
    hub.accept(&mut conn, &setup.key(), |_, _| {}).await;
    conn.send_value(&setup.start_job(1, 1));
    conn.events_until(|e| has_kind(e, "job_started")).await;
    let message = |epoch: u64, id: u128| {
        HubFrame::Message(JobMessage {
            job: JobId::new(1),
            attempt: AttemptNo::FIRST,
            lease_epoch: LeaseEpoch::new(epoch),
            message: MessageId::from_uuid(uuid::Uuid::from_u128(id)),
            question: None,
            text: "hello".into(),
        })
    };
    conn.send(&message(1, 7));
    conn.send(&message(1, 7));
    conn.send(&message(9, 8));
    let events = conn
        .events_until(|e| count_kind(e, "message_result") >= 4)
        .await;
    let states: Vec<(String, String)> = events
        .iter()
        .filter(|e| e["event"]["kind"] == "message_result")
        .map(|e| {
            let text = |key: &str| e["event"][key].as_str().unwrap_or_default().to_owned();
            (text("message")[35..].to_owned(), text("state"))
        })
        .collect();
    let of = |id: &str| -> Vec<&str> {
        states
            .iter()
            .filter(|(message, _)| message == id)
            .map(|(_, state)| state.as_str())
            .collect()
    };
    // This runtime cannot give its agent messages.
    assert_eq!(of("7"), ["received", "failed"]);
    assert_eq!(of("8"), ["received", "failed"]);
    node.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn a_stop_before_accepting_reports_stopped_not_started() -> TestResult {
    let mut hub = FakeHub::start().await?;
    let gate = Arc::new(Notify::new());
    let setup = Setup::new(Script::Complete, Some(gate.clone()))?;
    let node = setup.start(&hub).await?;
    let mut conn = hub.connection().await;
    hub.accept(&mut conn, &setup.key(), |_, _| {}).await;
    conn.send_value(&setup.start_job(1, 1));
    let mut preparing = false;
    for _ in 0..5 {
        let heartbeat = conn.heartbeat().await;
        if heartbeat["running"][0]["phase"] == "preparing" {
            preparing = true;
            break;
        }
    }
    assert!(preparing, "the attempt was not reported as preparing");
    conn.send(&stop_job(1, 1));
    let events = conn.events_until(|e| has_kind(e, "job_finished")).await;
    assert_eq!(count_kind(&events, "job_accepted"), 0);
    assert_eq!(count_kind(&events, "job_rejected"), 0);
    let finished = &events[0]["event"];
    assert_eq!(finished["outcome"], "stopped");
    assert_eq!(finished["exit"]["end"], "not_started");
    gate.notify_waiters();
    assert_eq!(setup.runtime.starts.load(Ordering::SeqCst), 0);
    node.shutdown().await?;
    Ok(())
}

/// A stop that must interrupt no job: declined while an attempt is being prepared, which then
/// goes on, as do new ones; once nothing runs, no new attempt gets in.
#[tokio::test]
async fn an_idle_node_closes_and_a_busy_one_does_not() -> TestResult {
    let mut hub = FakeHub::start().await?;
    let gate = Arc::new(Notify::new());
    let setup = Setup::new(Script::Complete, Some(gate.clone()))?;
    let node = setup.start(&hub).await?;
    let mut conn = hub.connection().await;
    hub.accept(&mut conn, &setup.key(), |_, _| {}).await;
    conn.send_value(&setup.start_job(1, 1));
    while conn.heartbeat().await["running"][0]["phase"] != "preparing" {}
    assert_eq!(node.close_if_idle(), Err(1));
    assert_eq!(conn.heartbeat().await["draining"], false);
    // A permit, whether or not the runtime waits already.
    gate.notify_one();
    let events = conn.events_until(|e| has_kind(e, "job_finished")).await;
    assert_eq!(count_kind(&events, "job_accepted"), 1);

    let deadline = tokio::time::Instant::now() + WAIT;
    while node.close_if_idle().is_err() {
        assert!(tokio::time::Instant::now() < deadline, "still busy");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    conn.send_value(&setup.start_job(2, 2));
    let events = conn.events_until(|e| has_kind(e, "job_rejected")).await;
    let rejected = events
        .iter()
        .find(|e| e["event"]["kind"] == "job_rejected")
        .ok_or("no rejection")?;
    assert_eq!(rejected["event"]["reason"], "draining");
    assert_eq!(setup.runtime.starts.load(Ordering::SeqCst), 1);
    node.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn attempts_left_by_a_crash_are_reported_lost() -> TestResult {
    let mut hub = FakeHub::start().await?;
    let setup = Setup::new(Script::Hang, None)?;
    let node = setup.start(&hub).await?;
    let mut conn = hub.connection().await;
    let (hello, _) = hub.accept(&mut conn, &setup.key(), |_, _| {}).await;
    conn.send_value(&setup.start_job(4, 9));
    let events = conn.events_until(|e| has_kind(e, "job_started")).await;
    conn.send(&ack(&hello, max_seq(&events)));
    conn.heartbeat().await;
    // A crash: the handle is dropped without shutdown.
    drop(node);
    drop(conn);

    let node = setup.start(&hub).await?;
    let mut conn = hub.connection().await;
    let (restarted, authenticate) = hub.accept(&mut conn, &setup.key(), |_, _| {}).await;
    assert_eq!(restarted.generation.get(), 2);
    assert_eq!(authenticate.running.len(), 1);
    assert_eq!(
        serde_json::to_value(authenticate.running[0].phase)?,
        "ended"
    );
    let events = conn.events_until(|e| has_kind(e, "job_finished")).await;
    let finished = &events
        .iter()
        .find(|e| e["event"]["kind"] == "job_finished")
        .map(|e| e["event"].clone())
        .unwrap_or_default();
    assert_eq!(finished["outcome"], "lost");
    assert_eq!(finished["leaseEpoch"], 9);
    assert_eq!(finished["treeGone"], true);
    // Never run again, even when the hub asks.
    conn.send_value(&setup.start_job(4, 9));
    let again = conn.events_until(|e| has_kind(e, "job_finished")).await;
    assert_eq!(count_kind(&again, "job_accepted"), 0);
    assert_eq!(setup.runtime.starts.load(Ordering::SeqCst), 1);
    node.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn collect_uploads_the_raw_archive() -> TestResult {
    let mut hub = FakeHub::start().await?;
    let setup = Setup::new(Script::Complete, None)?;
    let node = setup.start(&hub).await?;
    let mut conn = hub.connection().await;
    hub.accept(&mut conn, &setup.key(), |_, _| {}).await;
    conn.send_value(&setup.start_job(1, 1));
    conn.events_until(|e| has_kind(e, "job_finished")).await;
    // An item of a later version is skipped, not the whole frame; `otel` waits until the
    // attempt's telemetry endpoint is closed and does not keep the raw output back.
    conn.send_value(&serde_json::json!({
        "type": "collect",
        "job": 1,
        "attempt": 1,
        "leaseEpoch": 1,
        "items": ["otel", "flight_recording", "raw_output"],
    }));
    let events = conn.events_until(|e| has_kind(e, "artifact")).await;
    let artifact = &events
        .iter()
        .find(|e| e["event"]["kind"] == "artifact")
        .map(|e| e["event"].clone())
        .unwrap_or_default();
    assert_eq!(artifact["artifactKind"], "raw_output");
    assert_eq!(artifact["name"], "protocol.ndjson");
    let sha = artifact["sha256"].as_str().unwrap_or_default().to_owned();
    let archive = std::fs::read(
        JobDir::for_attempt(
            &setup.node_dir(),
            JobId::new(1),
            AttemptNo::FIRST,
            LeaseEpoch::new(1),
        )
        .raw_archive(),
    )?;
    let (complete, stored) = {
        let blobs = hub.shared.blobs.lock().unwrap_or_else(|e| e.into_inner());
        (
            blobs.complete.get(&sha).copied(),
            blobs.data.get(&sha).cloned(),
        )
    };
    assert_eq!(complete, Some(true));
    assert_eq!(stored, Some(archive));
    node.shutdown().await?;
    Ok(())
}

/// An upload that fails while the connection stays up is tried again without a new
/// connection, and what the hub asks for meanwhile follows.
#[tokio::test]
async fn a_failed_upload_is_tried_again_and_holds_nothing_back() -> TestResult {
    let mut hub = FakeHub::start().await?;
    let setup = Setup::new(Script::Complete, None)?;
    let node = setup.start(&hub).await?;
    let mut conn = hub.connection().await;
    hub.accept(&mut conn, &setup.key(), |_, _| {}).await;
    conn.send_value(&setup.start_job(1, 1));
    conn.events_until(|e| has_kind(e, "job_finished")).await;
    let dir = JobDir::for_attempt(
        &setup.node_dir(),
        JobId::new(1),
        AttemptNo::FIRST,
        LeaseEpoch::new(1),
    );
    std::fs::write(dir.path().join(ROLLOUT_FILE_NAME), "{}")?;
    let blobs = || hub.shared.blobs.lock().unwrap_or_else(|e| e.into_inner());
    let collect = |item: &str| {
        conn.send_value(&serde_json::json!({
            "type": "collect", "job": 1, "attempt": 1, "leaseEpoch": 1, "items": [item],
        }));
    };

    blobs().failing_uploads = 1;
    collect("raw_output");
    let deadline = tokio::time::Instant::now() + WAIT;
    while blobs().failed_uploads == 0 {
        assert!(tokio::time::Instant::now() < deadline, "nothing uploaded");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    collect("transcript");

    // Heartbeats keep coming, so waiting for the next frame does not end by itself.
    let events =
        tokio::time::timeout(WAIT, conn.events_until(|e| count_kind(e, "artifact") == 2)).await?;
    let kinds: Vec<&Value> = events
        .iter()
        .filter(|e| e["event"]["kind"] == "artifact")
        .map(|e| &e["event"]["artifactKind"])
        .collect();
    assert_eq!(kinds, ["raw_output", "transcript"]);
    node.shutdown().await?;
    Ok(())
}

/// The node records which files the hub has. Once it has them all and the job ended a week
/// ago, the job directory goes on the second look, and a later `collect` is ignored.
#[tokio::test]
async fn a_job_directory_goes_a_week_after_its_files_were_uploaded() -> TestResult {
    let mut hub = FakeHub::start().await?;
    let mut setup = Setup::new(Script::Complete, None)?;
    let node = setup.start(&hub).await?;
    let mut conn = hub.connection().await;
    hub.accept(&mut conn, &setup.key(), |_, _| {}).await;
    conn.send_value(&setup.start_job(1, 1));
    conn.events_until(|e| has_kind(e, "job_finished")).await;
    let collect = serde_json::json!({
        "type": "collect", "job": 1, "attempt": 1, "leaseEpoch": 1,
        "items": ["raw_output", "transcript"],
    });
    conn.send_value(&collect);
    let database = setup.node_dir().join("node.db");
    let states = || -> TestResult<(String, String, String)> {
        let db = rusqlite::Connection::open(&database)?;
        Ok(db.query_row(
            "SELECT raw_output_state, transcript_state, otel_state FROM job_dirs",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )?)
    };
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    loop {
        let (raw, transcript, otel) = states()?;
        if raw == "uploaded" && transcript != "pending" {
            assert_eq!(otel, "pending", "nobody asked for it");
            break;
        }
        assert!(tokio::time::Instant::now() < deadline, "{raw} {transcript}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    node.shutdown().await?;

    let dir = JobDir::for_attempt(
        &setup.node_dir(),
        JobId::new(1),
        AttemptNo::FIRST,
        LeaseEpoch::new(1),
    );
    assert!(dir.raw_archive().is_file());
    let db = rusqlite::Connection::open(setup.node_dir().join("node.db"))?;
    db.execute_batch(
        "UPDATE job_dirs SET otel_state = 'nothing';
         UPDATE launches SET ended_at_ms = ended_at_ms - 8 * 24 * 3600 * 1000;",
    )?;
    drop(db);
    setup.cleanup_interval = Some(Duration::from_millis(100));
    let node = setup.start(&hub).await?;
    let mut conn = hub.connection().await;
    hub.accept(&mut conn, &setup.key(), |_, _| {}).await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    while dir.path().exists() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the directory stays"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    // Ignored, not answered with notices about missing files; the next job's events follow.
    conn.send_value(&collect);
    conn.send_value(&setup.start_job(2, 2));
    let events = conn
        .events_until(|e| {
            e.iter()
                .any(|e| e["event"]["kind"] == "job_finished" && e["event"]["job"] == 2)
        })
        .await;
    let artifacts = events
        .iter()
        .filter(|e| e["event"]["kind"] == "artifact")
        .count();
    assert_eq!(artifacts, 1, "only the first one, sent again");
    assert!(!has_kind(&events, "notice"), "{events:?}");
    node.shutdown().await?;
    Ok(())
}

/// `collect {transcript}` uploads the runtime's transcript and sends the usage the runtime
/// reads from it: the records, a summary of the source and, last, the artifact, so that a
/// node stopping in between is asked again. An unreadable line becomes a notice.
#[tokio::test]
async fn collect_sends_the_usage_of_a_transcript() -> TestResult {
    let mut hub = FakeHub::start().await?;
    let setup = Setup::new(Script::Complete, None)?;
    let node = setup.start(&hub).await?;
    let mut conn = hub.connection().await;
    hub.accept(&mut conn, &setup.key(), |_, _| {}).await;
    conn.send_value(&setup.start_job(1, 1));
    conn.events_until(|e| has_kind(e, "job_finished")).await;
    let record = |id: &str, input: u64| {
        serde_json::json!({
            "timestamp": "2026-12-22T10:00:00Z", "type": "token_usage_record",
            "payload": { "thread_id": "thread-1", "response_id": id,
                         "usage": { "input_tokens": input, "cached_input_tokens": 0, "output_tokens": 3 } }
        })
        .to_string()
    };
    let rollout = [
        record("resp_a", 10),
        "not json".to_owned(),
        record("resp_b", 20),
    ]
    .join("\n");
    let dir = JobDir::for_attempt(
        &setup.node_dir(),
        JobId::new(1),
        AttemptNo::FIRST,
        LeaseEpoch::new(1),
    );
    std::fs::write(dir.path().join(ROLLOUT_FILE_NAME), rollout)?;
    conn.send_value(&serde_json::json!({
        "type": "collect", "job": 1, "attempt": 1, "leaseEpoch": 1, "items": ["transcript"],
    }));
    let events = conn
        .events_until(|e| has_kind(e, "artifact") && count_kind(e, "usage") == 2)
        .await;
    let seq_of = |kind: &str| -> Vec<u64> {
        events
            .iter()
            .filter(|e| e["event"]["kind"] == kind)
            .filter_map(|e| e["seq"].as_u64())
            .collect()
    };
    let usage: Vec<&Value> = events
        .iter()
        .filter(|e| e["event"]["kind"] == "usage")
        .map(|e| &e["event"]["record"])
        .collect();
    assert_eq!(usage[0]["source"], "codex_rollout");
    assert_eq!(usage[0]["requestId"], "resp_a");
    assert_eq!(usage[1]["inputUncached"], 20);
    let summary = events
        .iter()
        .find(|e| e["event"]["kind"] == "usage_summary")
        .map(|e| e["event"].clone())
        .unwrap_or_default();
    assert_eq!(summary["source"], "codex_rollout");
    assert_eq!(
        (summary["records"].as_u64(), summary["dropped"].as_u64()),
        (Some(2), Some(0))
    );
    let (usage_seqs, summary_seq, artifact_seq) =
        (seq_of("usage"), seq_of("usage_summary"), seq_of("artifact"));
    assert!(
        usage_seqs.iter().all(|s| summary_seq.iter().all(|t| s < t))
            && summary_seq
                .iter()
                .all(|s| artifact_seq.iter().all(|t| s < t)),
        "usage {usage_seqs:?}, summary {summary_seq:?}, artifact {artifact_seq:?}"
    );
    let notice = events
        .iter()
        .find(|e| e["event"]["code"] == "transcript_unreadable")
        .map(|e| {
            e["event"]["message"]
                .as_str()
                .unwrap_or_default()
                .to_owned()
        })
        .unwrap_or_default();
    assert!(notice.contains("line 2"), "{notice}");
    node.shutdown().await?;
    Ok(())
}

/// `authenticate` reaches the hub before the version is negotiated: a hub of 1.0 gets no
/// `mcp_commands` entry it could not read (protocol §5.1), a hub of 1.1 gets them all.
#[tokio::test]
async fn node_info_follows_the_hubs_version() -> TestResult {
    let mut hub = FakeHub::start().await?;
    hub.version = ProtocolVersion::new(1, 0);
    let mut setup = Setup::new(Script::Complete, None)?;
    let prefix = McpCommandRule::Prefix(vec!["npx".into(), "-y".into(), "some-mcp".into()]);
    setup.mcp_commands = vec!["uvx".into(), prefix.clone()];
    let node = setup.start(&hub).await?;
    let mut conn = hub.connection().await;
    let (_, older) = hub.accept(&mut conn, &setup.key(), |_, _| {}).await;
    assert_eq!(older.info.mcp_commands, vec![McpCommandRule::from("uvx")]);
    conn.close();
    hub.version = PROTOCOL_VERSION;
    let mut conn = hub.connection().await;
    let (_, current) = hub.accept(&mut conn, &setup.key(), |_, _| {}).await;
    assert_eq!(current.info.mcp_commands, vec!["uvx".into(), prefix]);
    node.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn a_second_node_program_is_refused() -> TestResult {
    let hub = FakeHub::start().await?;
    let setup = Setup::new(Script::Complete, None)?;
    let node = setup.start(&hub).await?;
    let second = setup.start(&hub).await;
    assert!(
        matches!(
            second,
            Err(NodeError::Platform(PlatformError::Locked { .. }))
        ),
        "{second:?}"
    );
    node.shutdown().await?;
    // Released on shutdown.
    let again = setup.start(&hub).await?;
    again.shutdown().await?;
    Ok(())
}

/// Skill bundles are fetched from the hub's blob endpoint while the attempt is prepared,
/// once per bundle however many attempts use it, and unpacked into each job directory's
/// `skills/<name>/` before the runtime prepares the launch plan. A bundle the hub does
/// not hold is a lasting rejection that names the skill.
#[tokio::test]
async fn skill_bundles_are_fetched_once_and_unpacked() -> TestResult {
    let mut hub = FakeHub::start().await?;
    let kit = bundle(&[("SKILL.md", b"# Kit\n"), ("scripts/run.sh", b"echo hi\n")]);
    let sha = Sha256Digest::of(&kit);
    hub.shared
        .blobs
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .served
        .insert(sha.to_hex(), kit.clone());
    let setup = Setup::new(Script::Complete, None)?;
    let node = setup.start(&hub).await?;
    let mut conn = hub.connection().await;
    hub.accept(&mut conn, &setup.key(), |_, _| {}).await;
    for (job, epoch) in [(1, 1), (2, 2)] {
        conn.send_value(&setup.start_job_with_skill(job, epoch, "kit", &kit));
        let events = conn.events_until(|e| has_kind(e, "job_finished")).await;
        let finished = events
            .iter()
            .find(|e| e["event"]["kind"] == "job_finished")
            .map(|e| e["event"].clone())
            .unwrap_or_default();
        assert_eq!(finished["outcome"], "completed", "{events:?}");
        let dir = JobDir::for_attempt(
            &setup.node_dir(),
            JobId::new(job),
            AttemptNo::FIRST,
            LeaseEpoch::new(epoch),
        );
        let skill = dir.skill_dir("kit").ok_or("bad skill name")?;
        assert_eq!(std::fs::read_to_string(skill.join("SKILL.md"))?, "# Kit\n");
        assert_eq!(
            std::fs::read_to_string(skill.join("scripts").join("run.sh"))?,
            "echo hi\n"
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join("bundles.txt"))?,
            format!("{}\n", sha.to_hex())
        );
    }
    let downloads = hub
        .shared
        .blobs
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .downloads;
    assert_eq!(downloads, 1, "the second attempt used the cached bundle");
    let cached = setup
        .node_dir()
        .join("bundles")
        .join(format!("{}.tar", sha.to_hex()));
    assert_eq!(std::fs::read(&cached)?, kit);

    conn.send_value(&setup.start_job_with_skill(3, 3, "gone", b"not on the hub"));
    let events = conn.events_until(|e| has_kind(e, "job_rejected")).await;
    let rejected = events
        .iter()
        .find(|e| e["event"]["kind"] == "job_rejected")
        .map(|e| e["event"].clone())
        .unwrap_or_default();
    assert_eq!(rejected["reason"], "invalid_request", "{rejected}");
    let detail = rejected["detail"].as_str().unwrap_or_default();
    assert!(
        detail.contains("skill `gone`") && detail.contains("404"),
        "{detail}"
    );
    assert_eq!(setup.runtime.starts.load(Ordering::SeqCst), 2);
    node.shutdown().await?;
    Ok(())
}

/// Crashes the node while it runs job 4 (epoch 9, with a key), with nothing acknowledged;
/// returns the `hello` it sent.
async fn leave_unsent_events(hub: &mut FakeHub, setup: &Setup) -> TestResult<Hello> {
    let node = setup.start(hub).await?;
    let mut conn = hub.connection().await;
    let (hello, _) = hub.accept(&mut conn, &setup.key(), |_, _| {}).await;
    let mut start = setup.start_job(4, 9);
    start["jobKey"] = "ab".repeat(16).into();
    conn.send_value(&start);
    conn.events_until(|e| has_kind(e, "job_started")).await;
    let heartbeat = conn.heartbeat().await;
    assert_eq!(heartbeat["running"][0]["jobKey"], "ab".repeat(16));
    drop(node);
    drop(conn);
    Ok(hello)
}

/// The node's data directory registered again, under another name or with another hub: the
/// new registration gets nothing of the old one's, and the epochs in the records are named
/// as another registration's, no sign that this hub lost state.
#[tokio::test]
async fn another_registration_starts_afresh() -> TestResult {
    let mut hub = FakeHub::start().await?;
    let mut setup = Setup::new(Script::Hang, None)?;
    let before = leave_unsent_events(&mut hub, &setup).await?;

    setup.token = NodeToken::generate();
    let node = setup.start(&hub).await?;
    let mut conn = hub.connection().await;
    let (hello, authenticate) = hub.accept(&mut conn, &setup.key(), |_, _| {}).await;
    assert_ne!(hello.stream_id, before.stream_id);
    assert_eq!(hello.generation.get(), 1);
    assert_eq!(hello.node_instance, before.node_instance);
    assert_eq!(authenticate.highest_seq, None);
    assert_eq!(authenticate.acked_seq, None);
    assert_eq!(authenticate.highest_lease_epoch, None);
    assert_eq!(authenticate.highest_job_id, None);
    assert_eq!(authenticate.foreign_lease_epoch, Some(LeaseEpoch::new(9)));
    assert!(authenticate.running.is_empty(), "{authenticate:?}");
    let heartbeat = conn.heartbeat().await;
    assert_eq!(heartbeat["outbox"]["pendingEvents"], 0, "{heartbeat}");
    // Another job of this hub has the old one's number.
    conn.send_value(&setup.start_job(4, 10));
    let events = conn.events_until(|e| has_kind(e, "job_started")).await;
    assert!(
        events.iter().all(|e| e["event"]["leaseEpoch"] == 10),
        "{events:?}"
    );
    assert_eq!(events[0]["seq"], 1);
    node.shutdown().await?;

    // The same registration again: nothing changes.
    drop(conn);
    let node = setup.start(&hub).await?;
    let mut conn = hub.connection().await;
    let (again, authenticate) = hub.accept(&mut conn, &setup.key(), |_, _| {}).await;
    assert_eq!(again.stream_id, hello.stream_id);
    assert_eq!(authenticate.highest_lease_epoch, Some(LeaseEpoch::new(10)));
    assert_eq!(authenticate.foreign_lease_epoch, Some(LeaseEpoch::new(9)));
    assert_eq!(authenticate.running.len(), 1);
    node.shutdown().await?;
    Ok(())
}

/// `qarig up` gives the hub's own node a fresh token at every start: that is the same
/// registration, and nothing is lost. A node of an earlier version remembers no token and
/// keeps its stream.
#[tokio::test]
async fn a_fresh_token_of_the_hubs_own_node_keeps_the_stream() -> TestResult {
    for upgraded in [false, true] {
        let mut hub = FakeHub::start().await?;
        let mut setup = Setup::new(Script::Hang, None)?;
        setup.hubs_own = !upgraded;
        let before = leave_unsent_events(&mut hub, &setup).await?;
        if upgraded {
            let db = rusqlite::Connection::open(setup.node_dir().join("node.db"))?;
            db.execute("UPDATE node_identity SET token_id = NULL", [])?;
        }
        setup.token = NodeToken::generate();
        let node = setup.start(&hub).await?;
        let mut conn = hub.connection().await;
        let (hello, authenticate) = hub.accept(&mut conn, &setup.key(), |_, _| {}).await;
        assert_eq!(hello.stream_id, before.stream_id);
        assert_eq!(authenticate.highest_lease_epoch, Some(LeaseEpoch::new(9)));
        assert_eq!(authenticate.foreign_lease_epoch, None);
        let events = conn.events_until(|e| has_kind(e, "job_finished")).await;
        assert!(has_kind(&events, "job_accepted"));
        node.shutdown().await?;
    }
    Ok(())
}
