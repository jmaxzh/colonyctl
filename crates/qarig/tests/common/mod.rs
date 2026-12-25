//! A small fake of the hub's HTTP API for the CLI and MCP tests: it records every request
//! and answers with what the test's script returns. It answers the health check like the
//! hub, with the proof for [`TOKEN`] (`docs/api.md` §2), and records those checks apart
//! from the other requests. It runs on its own thread and runtime and listens on
//! `127.0.0.1:0`.

#![allow(dead_code)]

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use axum::response::IntoResponse;
use qarig_protocol::Timestamp;
use qarig_protocol::api::{
    ApiError, ErrorDetail, HubChallenge, JobUntrusted, JobUsage, JobUsageSource, JobView,
    hub_proof, routes,
};
use qarig_protocol::domain::{JobState, Outcome, RuntimeId, Verdict};
use qarig_protocol::ids::{AgentName, JobId, NodeName, TaskId};
use serde_json::Value;
use tempfile::TempDir;

/// The API token the fake expects.
pub const TOKEN: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

/// A request the fake received.
#[derive(Debug, Clone)]
pub struct Recorded {
    pub method: String,
    pub path: String,
    pub query: Vec<(String, String)>,
    pub authorization: Option<String>,
    pub body: Value,
}

impl Recorded {
    pub fn query(&self, name: &str) -> Option<&str> {
        self.query
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, v)| v.as_str())
    }
}

type Script = dyn Fn(&Recorded) -> (u16, Value) + Send + Sync;

#[derive(Clone)]
struct Shared {
    log: Arc<Mutex<Vec<Recorded>>>,
    health_log: Arc<Mutex<Vec<Recorded>>>,
    script: Arc<Script>,
}

/// The running fake.
pub struct FakeApi {
    pub addr: SocketAddr,
    log: Arc<Mutex<Vec<Recorded>>>,
    health_log: Arc<Mutex<Vec<Recorded>>>,
    stop: Option<tokio::sync::oneshot::Sender<()>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl FakeApi {
    /// Starts the fake; `script` answers every request with a status and a JSON body.
    pub fn start(script: impl Fn(&Recorded) -> (u16, Value) + Send + Sync + 'static) -> Self {
        let log = Arc::new(Mutex::new(Vec::new()));
        let health_log = Arc::new(Mutex::new(Vec::new()));
        let shared = Shared {
            log: log.clone(),
            health_log: health_log.clone(),
            script: Arc::new(script),
        };
        let (addr_tx, addr_rx) = std::sync::mpsc::channel();
        let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
        let thread = std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap_or_else(|e| panic!("runtime: {e}"));
            runtime.block_on(async move {
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                    .await
                    .unwrap_or_else(|e| panic!("bind: {e}"));
                let _ = addr_tx.send(listener.local_addr().unwrap_or_else(|e| panic!("{e}")));
                let app = Router::new().fallback(handle).with_state(shared);
                let _ = axum::serve(listener, app)
                    .with_graceful_shutdown(async {
                        let _ = stop_rx.await;
                    })
                    .await;
            });
        });
        let addr = addr_rx
            .recv()
            .unwrap_or_else(|e| panic!("the fake API did not start: {e}"));
        Self {
            addr,
            log,
            health_log,
            stop: Some(stop_tx),
            thread: Some(thread),
        }
    }

    /// The requests received so far, health checks left out.
    pub fn requests(&self) -> Vec<Recorded> {
        self.log.lock().map(|l| l.clone()).unwrap_or_default()
    }

    /// The health checks received so far.
    pub fn health_checks(&self) -> Vec<Recorded> {
        self.health_log
            .lock()
            .map(|l| l.clone())
            .unwrap_or_default()
    }

    /// A data directory for `QARIG_HOME` pointing at this fake: `qarig.toml`
    /// with its port and the `api-token`.
    pub fn home(&self) -> TempDir {
        let dir = tempfile::Builder::new()
            .prefix("ch")
            .tempdir()
            .unwrap_or_else(|e| panic!("{e}"));
        write_home(dir.path(), self.addr.port());
        dir
    }
}

impl Drop for FakeApi {
    fn drop(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Writes `qarig.toml` (API port `port`) and the API token into `dir`.
pub fn write_home(dir: &Path, port: u16) {
    let node_port = if port == 1 { 2 } else { port - 1 };
    std::fs::write(
        dir.join("qarig.toml"),
        format!("[hub]\napi_port = {port}\nnode_port = {node_port}\n"),
    )
    .unwrap_or_else(|e| panic!("{e}"));
    std::fs::write(dir.join("api-token"), format!("{TOKEN}\n")).unwrap_or_else(|e| panic!("{e}"));
}

async fn handle(
    State(shared): State<Shared>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> impl IntoResponse {
    let query = uri
        .query()
        .map(|q| {
            url::form_urlencoded::parse(q.as_bytes())
                .map(|(k, v)| (k.into_owned(), v.into_owned()))
                .collect()
        })
        .unwrap_or_default();
    let recorded = Recorded {
        method: method.to_string(),
        path: uri.path().to_owned(),
        query,
        authorization: headers
            .get("authorization")
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned),
        body: serde_json::from_slice(&body).unwrap_or(Value::Null),
    };
    if recorded.path == routes::HEALTH {
        if let Ok(mut log) = shared.health_log.lock() {
            log.push(recorded.clone());
        }
        let proof = recorded
            .query("challenge")
            .and_then(|c| c.parse::<HubChallenge>().ok())
            .and_then(|c| hub_proof(TOKEN, &c).ok());
        let body = match proof {
            Some(proof) => serde_json::json!({"status": "ok", "proof": proof}),
            None => serde_json::json!({"status": "ok"}),
        };
        return (StatusCode::OK, axum::Json(body));
    }
    if let Ok(mut log) = shared.log.lock() {
        log.push(recorded.clone());
    }
    let (status, value) = if recorded.authorization.as_deref() != Some(&format!("Bearer {TOKEN}")) {
        error(ErrorDetail::Unauthorized, "bad token")
    } else {
        (shared.script)(&recorded)
    };
    (
        StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
        axum::Json(value),
    )
}

/// An error response with the status of its code.
pub fn error(detail: ErrorDetail, message: &str) -> (u16, Value) {
    let error = ApiError::new(detail, message);
    (error.http_status(), to_value(&error))
}

pub fn to_value<T: serde::Serialize>(value: &T) -> Value {
    serde_json::to_value(value).unwrap_or_else(|e| panic!("{e}"))
}

pub fn ts(text: &str) -> Timestamp {
    Timestamp::parse_rfc3339(text).unwrap_or_else(|e| panic!("{e}"))
}

/// A finished job, as the API shows it.
pub fn finished_job(id: u64) -> JobView {
    JobView {
        id: JobId::new(id),
        task: TaskId::new("cli:t"),
        title: format!("job {id}"),
        agent: AgentName::new("tester"),
        runtime: RuntimeId::Codex,
        model: None,
        node: Some(NodeName::new("local")),
        target_node: None,
        working_directory: None,
        commit: None,
        local: None,
        files: vec![],
        state: JobState::Finished,
        outcome: Some(Outcome::Completed),
        node_outcome: None,
        verdict: Some(Verdict::Passed),
        checks: None,
        question: None,
        continues: None,
        attempts: 1,
        queued_at: ts("2026-12-22T10:00:00Z"),
        started_at: Some(ts("2026-12-22T10:00:01Z")),
        finished_at: Some(ts("2026-12-22T10:05:00Z")),
        duration_ms: Some(299_000),
        last_activity_at: None,
        quiet_since: None,
        tokens: None,
        usage: JobUsage {
            source: JobUsageSource::None,
            reconciled: None,
        },
        waiting_for: None,
        last_rejection: None,
        stop: None,
        untrusted: JobUntrusted {
            final_message: Some("All tests passed.".to_owned()),
            ..JobUntrusted::default()
        },
    }
}

/// A running job.
pub fn running_job(id: u64) -> JobView {
    JobView {
        state: JobState::Running,
        outcome: None,
        verdict: None,
        finished_at: None,
        untrusted: JobUntrusted::default(),
        ..finished_job(id)
    }
}

/// The qarig binary.
pub fn binary() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_qarig"))
}

/// A free port nothing listens on (bound and released).
pub fn closed_port() -> u16 {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap_or_else(|e| panic!("{e}"));
    listener.local_addr().map(|a| a.port()).unwrap_or(1)
}
