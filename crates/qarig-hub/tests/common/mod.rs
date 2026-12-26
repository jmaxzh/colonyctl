//! Shared helpers for the hub's integration tests: a hub on `127.0.0.1:0` in a temporary
//! directory, an API client, and a scripted fake node that speaks the node protocol.

#![allow(dead_code, reason = "each test binary uses a different subset")]

use std::error::Error;
use std::net::{Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use qarig_hub::{Hub, HubHandle, HubOptions};
use qarig_protocol::Timestamp;
use qarig_protocol::config::HubConfig;
use qarig_protocol::domain::{Permissions, Platform, RuntimeId};
use qarig_protocol::ids::{
    BootId, Generation, InstanceId, JobId, LeaseEpoch, NodeName, ResourceName, Seq, StreamId,
};
use qarig_protocol::node::auth::{AuthRole, AuthTranscript, NodeToken, Nonce};
use qarig_protocol::node::{
    Authenticate, EventBatch, EventEnvelope, Heartbeat, Hello, HubFrame, KnownEvent, NodeEvent,
    NodeFrame, NodeInfo, OsInfo, OutboxStats, PROTOCOL_VERSION, ProtocolVersion, Rejected,
    ResourceInfo, ResourceStatus, RunningAttempt, RuntimeInfo, Software, Welcome, decode_frame,
    encode_frame,
};
use qarig_protocol::usage::RateLimitSnapshot;
use serde::Serialize;
use serde::de::DeserializeOwned;
use tempfile::TempDir;
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

pub type TestResult<T = ()> = Result<T, Box<dyn Error + Send + Sync>>;

/// How long tests wait for something the hub does in the background.
pub const WAIT: Duration = Duration::from_secs(10);

/// The workspace root fake nodes allow.
pub const WORK_ROOT: &str = "/work";

pub const DEFAULT_CONFIG: &str = r#"
[agents.tester]
runtime = "codex"
permissions = "workspace-write"

[agents.phone-tester]
runtime = "codex"
permissions = "workspace-write"
requires = { resources = ["phone"] }
"#;

/// A hub in a temporary directory.
pub struct TestHub {
    pub hub: HubHandle,
    pub dir: TempDir,
    pub api: Api,
}

impl TestHub {
    pub async fn start() -> TestResult<Self> {
        Self::start_with(DEFAULT_CONFIG).await
    }

    pub async fn start_with(config: &str) -> TestResult<Self> {
        let dir = tempfile::Builder::new().prefix("ch").tempdir()?;
        Self::start_in(dir, config).await
    }

    pub async fn start_in(dir: TempDir, config: &str) -> TestResult<Self> {
        Self::start_changed(dir, config, |_| {}).await
    }

    /// Starts a hub in an existing directory, `after_restore` like `up --after-restore`.
    pub async fn start_in_with(
        dir: TempDir,
        config: &str,
        after_restore: bool,
    ) -> TestResult<Self> {
        Self::start_changed(dir, config, |options| options.after_restore = after_restore).await
    }

    /// Starts a hub in an existing directory; `change` gets its options before.
    pub async fn start_changed(
        dir: TempDir,
        config: &str,
        change: impl FnOnce(&mut HubOptions),
    ) -> TestResult<Self> {
        let config = HubConfig::from_toml_str(config)?;
        let any = SocketAddr::from((Ipv4Addr::LOCALHOST, 0));
        let mut options = HubOptions::new(dir.path().join("home"), config);
        options.api_addr = any;
        options.node_addr = any;
        change(&mut options);
        let hub = Hub::start(options).await?;
        let token = std::fs::read_to_string(dir.path().join("home").join("api-token"))?;
        let api = Api::new(hub.api_url(), token.trim().to_owned());
        Ok(Self { hub, dir, api })
    }

    /// Stops the hub and starts it again in the same directory.
    pub async fn restart(self, config: &str) -> TestResult<Self> {
        self.hub.shutdown().await?;
        Self::start_in(self.dir, config).await
    }

    /// Stops the hub, copies its database aside (a backup) and starts it again.
    pub async fn back_up(self, config: &str) -> TestResult<Self> {
        self.hub.shutdown().await?;
        let home = self.dir.path().join("home");
        std::fs::copy(home.join("qarig.db"), self.dir.path().join("backup.db"))?;
        Self::start_in(self.dir, config).await
    }

    /// Stops the hub, puts the database from [`Self::back_up`] back and starts it,
    /// `after_restore` like `up --after-restore`.
    pub async fn restore(self, config: &str, after_restore: bool) -> TestResult<Self> {
        self.hub.shutdown().await?;
        let home = self.dir.path().join("home");
        for leftover in ["qarig.db-wal", "qarig.db-shm"] {
            match std::fs::remove_file(home.join(leftover)) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
                _ => {}
            }
        }
        std::fs::copy(self.dir.path().join("backup.db"), home.join("qarig.db"))?;
        Self::start_in_with(self.dir, config, after_restore).await
    }

    pub fn data_dir(&self) -> PathBuf {
        self.dir.path().join("home")
    }

    /// A read-only connection to the hub's database.
    pub fn db(&self) -> TestResult<rusqlite::Connection> {
        Ok(rusqlite::Connection::open_with_flags(
            self.data_dir().join("qarig.db"),
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )?)
    }

    pub fn count(&self, sql: &str) -> TestResult<i64> {
        Ok(self.db()?.query_row(sql, [], |r| r.get(0))?)
    }

    /// Changes the running hub's database, for tests that would otherwise wait for the
    /// clock (for example moving a recorded time back).
    pub fn write_db(&self, sql: &str) -> TestResult<usize> {
        let conn = rusqlite::Connection::open(self.data_dir().join("qarig.db"))?;
        conn.busy_timeout(WAIT)?;
        Ok(conn.execute(sql, [])?)
    }

    pub async fn provision(&self, name: &str) -> TestResult<NodeToken> {
        Ok(self.hub.provision_node(&NodeName::new(name)).await?)
    }

    /// Provisions `name` and connects a fake node that offers `info`.
    pub async fn node(&self, name: &str, info: NodeInfo) -> TestResult<FakeNode> {
        let token = self.provision(name).await?;
        let spec = NodeSpec::new(token, info);
        FakeNode::connect(&self.hub.node_url(), spec)
            .await?
            .map_err(|r| format!("rejected: {r:?}").into())
    }

    pub async fn shutdown(self) -> TestResult {
        self.hub.shutdown().await?;
        Ok(())
    }
}

/// A minimal API client.
#[derive(Clone)]
pub struct Api {
    pub base: String,
    pub token: String,
    pub client: reqwest::Client,
}

impl Api {
    pub fn new(base: String, token: String) -> Self {
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap_or_default();
        Self {
            base,
            token,
            client,
        }
    }

    pub fn url(&self, path: &str) -> String {
        format!("{}{path}", self.base)
    }

    pub async fn get<T: DeserializeOwned>(&self, path: &str) -> TestResult<T> {
        let response = self
            .client
            .get(self.url(path))
            .bearer_auth(&self.token)
            .send()
            .await?;
        let status = response.status();
        let text = response.text().await?;
        if !status.is_success() {
            return Err(format!("GET {path}: {status} {text}").into());
        }
        Ok(serde_json::from_str(&text)?)
    }

    /// Posts JSON and returns the status and the body as JSON.
    pub async fn post<B: Serialize>(
        &self,
        path: &str,
        body: &B,
    ) -> TestResult<(u16, serde_json::Value)> {
        let response = self
            .client
            .post(self.url(path))
            .bearer_auth(&self.token)
            .json(body)
            .send()
            .await?;
        let status = response.status().as_u16();
        let text = response.text().await?;
        let value = serde_json::from_str(&text).unwrap_or(serde_json::Value::String(text));
        Ok((status, value))
    }

    /// Dispatches `agent` and returns the status and body.
    pub async fn dispatch(
        &self,
        agent: &str,
        prompt: &str,
        extra: serde_json::Value,
    ) -> TestResult<(u16, serde_json::Value)> {
        let mut body = serde_json::json!({
            "agent": agent,
            "prompt": prompt,
            "dispatcher": {"kind": "cli", "sessionId": null, "turnId": null},
            "workspace": {"kind": "directory", "path": format!("{WORK_ROOT}/repo")},
        });
        if let (Some(target), Some(extra)) = (body.as_object_mut(), extra.as_object()) {
            for (k, v) in extra {
                target.insert(k.clone(), v.clone());
            }
        }
        self.post("/api/v1/jobs", &body).await
    }

    /// Dispatches and returns the new job's id.
    pub async fn dispatch_ok(&self, agent: &str, prompt: &str) -> TestResult<u64> {
        let (status, body) = self.dispatch(agent, prompt, serde_json::json!({})).await?;
        if status != 201 {
            return Err(format!("dispatch: {status} {body}").into());
        }
        body["job"].as_u64().ok_or_else(|| "no job id".into())
    }

    pub async fn job(&self, id: u64) -> TestResult<serde_json::Value> {
        self.get(&format!("/api/v1/jobs/{id}")).await
    }

    /// Waits until the job's view satisfies `check`.
    pub async fn job_until(
        &self,
        id: u64,
        check: impl Fn(&serde_json::Value) -> bool,
    ) -> TestResult<serde_json::Value> {
        let deadline = tokio::time::Instant::now() + WAIT;
        loop {
            let job = self.job(id).await?;
            if check(&job) {
                return Ok(job);
            }
            if tokio::time::Instant::now() >= deadline {
                return Err(format!("job {id} did not reach the expected state: {job}").into());
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }
}

/// What a fake node offers: Codex, `workspace-write`, workspaces under [`WORK_ROOT`].
pub fn node_info(resources: &[&str]) -> NodeInfo {
    NodeInfo {
        software: Software {
            name: "fake-node".into(),
            version: "0.0.0".into(),
        },
        os: OsInfo {
            platform: Some(Platform::Linux),
            name: "Linux".into(),
            version: "6".into(),
            arch: "x86_64".into(),
        },
        interactive_session: Some(true),
        runtimes: vec![RuntimeInfo {
            runtime: RuntimeId::Codex,
            installed: true,
            version: Some("0.179.0".into()),
            logged_in: Some(true),
            billing_mode: None,
            warnings: vec![],
            capabilities: None,
            models: vec![],
            automatic_model: None,
        }],
        resources: resources
            .iter()
            .map(|r| ResourceInfo {
                name: ResourceName::new(*r),
                description: None,
            })
            .collect(),
        labels: vec![],
        max_parallel: 1,
        allowed_runtimes: vec![RuntimeId::Codex],
        max_permissions: Permissions::WorkspaceWrite,
        accepts_inline_definitions: false,
        mcp_commands: vec![],
        mcp_urls: vec![],
        mcp_secrets: vec![],
        workspace_roots: vec![WORK_ROOT.into()],
        repos: vec![],
        user_plugins: false,
        checks: true,
        continues: true,
        files: true,
        commands: true,
    }
}

/// How a fake node identifies itself and what it reports in `authenticate`.
#[derive(Clone)]
pub struct NodeSpec {
    pub token: NodeToken,
    pub protocol: ProtocolVersion,
    pub instance: InstanceId,
    pub boot: BootId,
    pub stream: StreamId,
    pub generation: Generation,
    pub info: NodeInfo,
    pub running: Vec<RunningAttempt>,
    pub highest_seq: Option<u64>,
    pub acked_seq: Option<u64>,
    pub highest_lease_epoch: Option<u64>,
    pub highest_job_id: Option<u64>,
    pub foreign_lease_epoch: Option<u64>,
}

impl NodeSpec {
    pub fn new(token: NodeToken, info: NodeInfo) -> Self {
        Self {
            token,
            protocol: PROTOCOL_VERSION,
            instance: InstanceId::new_random(),
            boot: BootId::new("boot-1"),
            stream: StreamId::new_random(),
            generation: Generation::new(1),
            info,
            running: vec![],
            highest_seq: None,
            acked_seq: None,
            highest_lease_epoch: None,
            highest_job_id: None,
            foreign_lease_epoch: None,
        }
    }
}

type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

/// A scripted node.
pub struct FakeNode {
    ws: Socket,
    pub spec: NodeSpec,
    pub welcome: Welcome,
    pub next_seq: u64,
}

/// Opens a raw WebSocket to the node port.
pub async fn raw_socket(url: &str) -> TestResult<Socket> {
    let (ws, _) = tokio_tungstenite::connect_async(url).await?;
    Ok(ws)
}

pub async fn send_frame(ws: &mut Socket, frame: &NodeFrame) -> TestResult {
    ws.send(Message::text(encode_frame(frame)?)).await?;
    Ok(())
}

/// The next hub frame, or `None` when the connection closed.
pub async fn recv_frame(ws: &mut Socket, timeout: Duration) -> TestResult<Option<HubFrame>> {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let next = tokio::time::timeout_at(deadline, ws.next())
            .await
            .map_err(|_| "no frame from the hub in time")?;
        match next {
            None | Some(Err(_)) => return Ok(None),
            Some(Ok(Message::Text(text))) => return Ok(Some(decode_frame(text.as_str())?)),
            Some(Ok(Message::Close(_))) => return Ok(None),
            Some(Ok(_)) => {}
        }
    }
}

pub fn hello(spec: &NodeSpec, nonce: Nonce) -> NodeFrame {
    NodeFrame::Hello(Hello {
        protocol: spec.protocol,
        token_id: spec.token.id().clone(),
        node_nonce: nonce,
        node_instance: spec.instance,
        boot_id: spec.boot.clone(),
        stream_id: spec.stream,
        generation: spec.generation,
        software: Software {
            name: "fake-node".into(),
            version: "0.0.0".into(),
        },
    })
}

impl FakeNode {
    /// Connects and authenticates; `Err(rejected)` when the hub refuses.
    pub async fn connect(url: &str, spec: NodeSpec) -> TestResult<Result<Self, Rejected>> {
        let mut ws = raw_socket(url).await?;
        let nonce = Nonce::random();
        send_frame(&mut ws, &hello(&spec, nonce)).await?;
        let challenge = match recv_frame(&mut ws, WAIT).await? {
            Some(HubFrame::Challenge(c)) => c,
            Some(HubFrame::Rejected(r)) => return Ok(Err(r)),
            other => return Err(format!("expected challenge, got {other:?}").into()),
        };
        let transcript = AuthTranscript {
            token_id: spec.token.id().clone(),
            node_version: spec.protocol,
            hub_version: challenge.protocol,
            node_nonce: nonce,
            hub_nonce: challenge.hub_nonce,
            node_instance: spec.instance,
            hub_instance: challenge.hub_instance,
            boot_id: spec.boot.clone(),
            stream_id: spec.stream,
            generation: spec.generation,
        };
        let key = spec.token.auth_key();
        transcript.verify(&key, AuthRole::Hub, &challenge.hub_proof)?;
        let proof = transcript.prove(&key, AuthRole::Node)?;
        send_frame(
            &mut ws,
            &NodeFrame::Authenticate(Authenticate {
                node_proof: proof,
                highest_seq: spec.highest_seq.map(Seq::new),
                acked_seq: spec.acked_seq.map(Seq::new),
                highest_lease_epoch: spec.highest_lease_epoch.map(LeaseEpoch::new),
                highest_job_id: spec.highest_job_id.map(JobId::new),
                foreign_lease_epoch: spec.foreign_lease_epoch.map(LeaseEpoch::new),
                info: spec.info.clone(),
                running: spec.running.clone(),
            }),
        )
        .await?;
        let welcome = match recv_frame(&mut ws, WAIT).await? {
            Some(HubFrame::Welcome(w)) => w,
            Some(HubFrame::Rejected(r)) => return Ok(Err(r)),
            other => return Err(format!("expected welcome, got {other:?}").into()),
        };
        let next_seq = spec.highest_seq.unwrap_or(0) + 1;
        Ok(Ok(Self {
            ws,
            spec,
            welcome,
            next_seq,
        }))
    }

    pub async fn send(&mut self, frame: &NodeFrame) -> TestResult {
        send_frame(&mut self.ws, frame).await
    }

    /// The next frame that is not an `ack` or `config`.
    pub async fn command(&mut self) -> TestResult<HubFrame> {
        loop {
            match recv_frame(&mut self.ws, WAIT).await? {
                Some(HubFrame::Ack(_) | HubFrame::Config(_)) => {}
                Some(frame) => return Ok(frame),
                None => return Err("the hub closed the connection".into()),
            }
        }
    }

    /// The next frame of any kind.
    pub async fn frame(&mut self) -> TestResult<Option<HubFrame>> {
        recv_frame(&mut self.ws, WAIT).await
    }

    /// Asserts that no command arrives within `quiet`.
    pub async fn no_command(&mut self, quiet: Duration) -> TestResult {
        loop {
            match recv_frame(&mut self.ws, quiet).await {
                Err(_) => return Ok(()),
                Ok(Some(HubFrame::Ack(_) | HubFrame::Config(_))) => {}
                Ok(other) => return Err(format!("unexpected frame: {other:?}").into()),
            }
        }
    }

    /// Sends raw event JSON values with explicit sequence numbers and returns the ack.
    pub async fn send_raw_events(
        &mut self,
        events: Vec<(u64, serde_json::Value)>,
    ) -> TestResult<u64> {
        let envelopes = events
            .into_iter()
            .map(|(seq, value)| -> TestResult<EventEnvelope> {
                Ok(EventEnvelope {
                    seq: Seq::new(seq),
                    node_time: Timestamp::now(),
                    boot_id: self.spec.boot.clone(),
                    moved_from: None,
                    event: serde_json::from_value::<NodeEvent>(value)?,
                })
            })
            .collect::<TestResult<Vec<_>>>()?;
        self.send(&NodeFrame::EventBatch(EventBatch {
            stream_id: self.spec.stream,
            generation: self.spec.generation,
            events: envelopes,
        }))
        .await?;
        self.ack().await
    }

    /// Sends known events with the next sequence numbers and returns the ack.
    pub async fn events(&mut self, events: Vec<KnownEvent>) -> TestResult<u64> {
        let mut raw = Vec::new();
        for event in events {
            raw.push((
                self.next_seq,
                serde_json::to_value(NodeEvent::Known(event))?,
            ));
            self.next_seq += 1;
        }
        self.send_raw_events(raw).await
    }

    /// Waits for the next ack.
    pub async fn ack(&mut self) -> TestResult<u64> {
        loop {
            match recv_frame(&mut self.ws, WAIT).await? {
                Some(HubFrame::Ack(ack)) => return Ok(ack.upto_seq.get()),
                Some(
                    HubFrame::Config(_)
                    | HubFrame::StartJob(_)
                    | HubFrame::StopJob(_)
                    | HubFrame::Collect(_),
                ) => {}
                other => return Err(format!("expected ack, got {other:?}").into()),
            }
        }
    }

    pub async fn heartbeat(&mut self, running: Vec<RunningAttempt>) -> TestResult {
        self.heartbeat_with(running, vec![]).await
    }

    pub async fn heartbeat_with(
        &mut self,
        running: Vec<RunningAttempt>,
        resources: Vec<ResourceStatus>,
    ) -> TestResult {
        self.send_heartbeat(running, resources, vec![]).await
    }

    /// A heartbeat of an idle node that reports these quotas.
    pub async fn heartbeat_quota(&mut self, rate_limits: Vec<RateLimitSnapshot>) -> TestResult {
        self.send_heartbeat(vec![], vec![], rate_limits).await
    }

    async fn send_heartbeat(
        &mut self,
        running: Vec<RunningAttempt>,
        resources: Vec<ResourceStatus>,
        rate_limits: Vec<RateLimitSnapshot>,
    ) -> TestResult {
        let frame = NodeFrame::Heartbeat(Heartbeat {
            node_time: Timestamp::now(),
            boot_id: self.spec.boot.clone(),
            running,
            resources,
            free_disk_bytes: None,
            rate_limits,
            outbox: OutboxStats::default(),
            draining: false,
        });
        self.send(&frame).await
    }

    pub async fn close(mut self) -> TestResult {
        let _ = self.ws.close(None).await;
        Ok(())
    }
}

/// Waits until `check` returns `Some`.
pub async fn eventually<T, F, Fut>(mut check: F) -> TestResult<T>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = TestResult<Option<T>>>,
{
    let deadline = tokio::time::Instant::now() + WAIT;
    loop {
        if let Some(value) = check().await? {
            return Ok(value);
        }
        if tokio::time::Instant::now() >= deadline {
            return Err("condition not met in time".into());
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}
