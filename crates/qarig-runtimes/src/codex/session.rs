//! A running `codex app-server`: starting it, the session, and short-lived app-server
//! calls for `detect` and `quota`.
//!
//! A background task (the pump) reads what Codex sends: notifications become steps and
//! events ([`super::parse`]), server requests are answered at once from the
//! [`crate::ApprovalPolicy`], and when Codex exits without the node disposing the
//! session, it reports [`SessionEvent::Exited`]. Codex's exit is watched on the root
//! process itself: processes Codex started may outlive it and keep its output open.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use qarig_platform::ProcessTree;
use qarig_protocol::ids::SessionId;
use qarig_protocol::node::{ActiveMcpServer, ExitInfo, NoticeLevel, ProcessEnd};
use qarig_protocol::steps::{StepPayload, lifecycle};
use serde_json::{Value, json};
use tokio::process::Command;
use tokio::sync::mpsc::Receiver;
use tokio::task::JoinHandle;

use super::args::SessionPlan;
use super::discover::version_warning;
use super::parse::{self, PARSER_VERSION, Parsed, Parser};
use super::rpc::{Incoming, METHOD_NOT_FOUND, RpcClient};
use crate::RuntimeError;
use crate::approval::{AgentRequest, Decision};
use crate::info::BillingMode;
use crate::io::{
    SessionDetails, SessionEvent, SessionExit, SessionIo, StepDraft, exit_info, process_identity,
};
use crate::plan::LaunchPlan;
use crate::runtime::{AgentSession, SessionRef, Steered};
use crate::stderr::Stderr;
use qarig_protocol::Timestamp;
use qarig_protocol::domain::RuntimeId;
use qarig_protocol::steps::RawSpan;

/// How long each request while starting may take (`thread/start` waits for MCP servers).
const START_TIMEOUT: Duration = Duration::from_secs(120);
/// How long `turn/start` and `turn/interrupt` may take to be accepted.
const TURN_TIMEOUT: Duration = Duration::from_secs(60);
/// How long `turn/steer` may take to be answered (0.2 s when tried).
const STEER_TIMEOUT: Duration = Duration::from_secs(15);
/// How long short-lived app-server calls may take.
pub(crate) const PROBE_TIMEOUT: Duration = Duration::from_secs(30);

/// How long an answer may take that a job can do without: `model/list`, for which Codex may ask
/// its vendor first, and what `detect` asks besides the login.
pub(crate) const EXTRA_TIMEOUT: Duration = Duration::from_secs(10);
/// How long ending a process tree may take before it is reported as still running.
const KILL_TIMEOUT: Duration = Duration::from_secs(10);
/// How long to wait for the exit status after Codex's output ended.
const EXIT_STATUS_WAIT: Duration = Duration::from_secs(2);
/// How long `dispose` lets the pump finish the messages Codex sent before it exited.
const PUMP_DRAIN: Duration = Duration::from_secs(2);
/// How often a process is polled while waiting for it.
const POLL: Duration = Duration::from_millis(25);
/// How often the pump checks whether Codex itself has exited.
const ROOT_POLL: Duration = Duration::from_millis(200);
/// How long Codex's output may stay open after Codex itself exited: processes it started
/// inherit its output (on Windows every child inherits the handles) and may keep it open.
const OUTPUT_AFTER_EXIT: Duration = Duration::from_secs(2);
/// The most pages of `mcpServerStatus/list` read.
const MAX_STATUS_PAGES: usize = 50;

type SharedTree = Arc<tokio::sync::Mutex<Option<ProcessTree>>>;

/// What the session and its pump share.
#[derive(Debug, Default)]
struct State {
    /// The turn in progress, for `interrupt`.
    current_turn: Option<String>,
    /// Turns that ended, so a late `turn/start` answer does not revive one.
    finished: HashSet<String>,
    /// Whether an interrupt was sent.
    interrupted: bool,
    /// Whether the node is disposing the session (then an exit is expected).
    disposing: bool,
}

fn lock(state: &Mutex<State>) -> std::sync::MutexGuard<'_, State> {
    state.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A Codex session ([`AgentSession`]).
pub(crate) struct CodexSession {
    client: Arc<RpcClient>,
    tree: SharedTree,
    state: Arc<Mutex<State>>,
    pump: Option<JoinHandle<()>>,
    plan: SessionPlan,
    session: SessionRef,
    io: SessionIo,
    thread_id: String,
    turns: u32,
}

impl std::fmt::Debug for CodexSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CodexSession")
            .field("session", &self.session)
            .finish_non_exhaustive()
    }
}

impl Drop for CodexSession {
    fn drop(&mut self) {
        // The pump holds the process tree; without it the tree is dropped and ended.
        if let Some(pump) = self.pump.take() {
            pump.abort();
        }
    }
}

/// What `thread/start` reported.
struct Established {
    thread_id: String,
    transcript: Option<PathBuf>,
    version: Option<String>,
    model: Option<String>,
}

/// Spawns Codex from a resolved plan and establishes the session.
pub(crate) async fn start(plan: LaunchPlan, io: SessionIo) -> Result<CodexSession, RuntimeError> {
    let settings = SessionPlan::from_plan(&plan)?;
    let mut tree = ProcessTree::spawn(plan.command()?)?;
    if let Some(crate::plan::EnvValue::Literal(marker)) =
        plan.env.get(qarig_platform::ATTEMPT_MARKER_ENV_VAR)
    {
        tree = tree.with_marker(qarig_platform::AttemptMarker::from_value(marker.clone()));
    }
    let identity = tree.identity();
    let (stdin, stdout, stderr) = match (tree.take_stdin(), tree.take_stdout(), tree.take_stderr())
    {
        (Some(stdin), Some(stdout), Some(stderr)) => (stdin, stdout, stderr),
        _ => {
            return Err(RuntimeError::Protocol(
                "Codex was started without pipes".to_owned(),
            ));
        }
    };
    let (client, incoming) = RpcClient::start(stdout, stdin, Some(io.archive.clone()));
    let mut stderr = Stderr::read(stderr, io.archive.clone());
    let tree: SharedTree = Arc::new(tokio::sync::Mutex::new(Some(tree)));

    let established = async {
        io.events
            .emit(SessionEvent::Spawned {
                process: process_identity(identity),
            })
            .await?;
        let established = establish(&client, &settings).await?;
        io.events
            .emit(SessionEvent::SessionStarted {
                session_id: SessionId::new(&established.thread_id),
                runtime_version: established.version.clone(),
                transcript: established.transcript.clone(),
            })
            .await?;
        if let Some(warning) = established.version.as_deref().and_then(version_warning) {
            io.events
                .notice(NoticeLevel::Warning, "unknown_cli_version", warning)
                .await?;
        }
        let listed = mcp_server_status(&client).await?;
        let user_servers = check_isolation(&client, &listed, &settings).await?;
        let billing = account_billing(&client).await;
        io.events
            .emit(SessionEvent::SessionInfo(session_details(
                &established,
                &settings,
                &listed,
                &user_servers,
                billing,
            )))
            .await?;
        Ok::<_, RuntimeError>(established)
    }
    .await;
    let established = match established {
        Ok(established) => established,
        Err(e) => {
            client.close_stdin(super::rpc::WRITE_TIMEOUT).await;
            if let Some(mut tree) = tree.lock().await.take() {
                let _ = tree.kill_tree(KILL_TIMEOUT).await;
            }
            // Whatever the error is: then everything is in the archive too.
            let said = stderr.last_lines().await;
            return Err(explain(e, &said, &io));
        }
    };

    let session_id = SessionId::new(&established.thread_id);
    let state = Arc::new(Mutex::new(State::default()));
    let pump = Pump {
        client: Arc::clone(&client),
        io: io.clone(),
        state: Arc::clone(&state),
        tree: Arc::clone(&tree),
        stderr,
        parser: Parser::new(
            session_id.clone(),
            settings.cwd.clone(),
            established.model.clone().or_else(|| settings.model.clone()),
            settings.output_schema.is_some(),
        )
        .copied(settings.fork.is_some(), settings.fork_usage),
    };
    let pump = tokio::spawn(pump.run(incoming));
    Ok(CodexSession {
        session: SessionRef {
            runtime: RuntimeId::Codex,
            job: settings.job,
            attempt: settings.attempt,
            lease_epoch: settings.lease_epoch,
            session_id,
            job_dir: settings.job_dir.clone(),
            working_dir: settings.cwd.clone(),
            transcript: established.transcript,
            runtime_version: established.version,
        },
        client,
        tree,
        state,
        pump: Some(pump),
        plan: settings,
        io,
        thread_id: established.thread_id,
        turns: 0,
    })
}

/// A start error with what Codex wrote to stderr when it exited.
fn explain(error: RuntimeError, stderr: &str, io: &SessionIo) -> RuntimeError {
    match error {
        RuntimeError::SessionEnded => {
            let tail = io.redactor.redact_str(stderr);
            if tail.is_empty() {
                RuntimeError::Agent("Codex exited while the session was being started".to_owned())
            } else {
                RuntimeError::Agent(format!(
                    "Codex exited while the session was being started: {tail}"
                ))
            }
        }
        other => other,
    }
}

async fn initialize(client: &RpcClient, timeout: Duration) -> Result<(), RuntimeError> {
    client
        .request(
            "initialize",
            json!({
                "clientInfo": {
                    "name": "qarig",
                    "title": "qarig",
                    "version": env!("CARGO_PKG_VERSION"),
                }
            }),
            timeout,
        )
        .await?;
    client.notify("initialized", None).await
}

async fn establish(
    client: &RpcClient,
    settings: &SessionPlan,
) -> Result<Established, RuntimeError> {
    initialize(client, START_TIMEOUT).await?;
    client
        .request(
            "skills/extraRoots/set",
            json!({ "extraRoots": settings.skill_roots }),
            START_TIMEOUT,
        )
        .await?;
    let started = client
        .request(
            settings.thread_method(),
            settings.thread_start_params(),
            START_TIMEOUT,
        )
        .await?;
    let thread = &started["thread"];
    let thread_id = thread["id"]
        .as_str()
        .filter(|id| !id.is_empty())
        .ok_or_else(|| {
            RuntimeError::Protocol(format!(
                "`{}` returned no thread id",
                settings.thread_method()
            ))
        })?;
    check_sandbox(&started["sandbox"], &settings.sandbox, &settings.cwd)?;
    let text = |value: &Value| value.as_str().filter(|s| !s.is_empty()).map(str::to_owned);
    Ok(Established {
        thread_id: thread_id.to_owned(),
        transcript: text(&thread["path"]).map(PathBuf::from),
        version: text(&thread["cliVersion"]),
        model: text(&started["model"]),
    })
}

/// Refuses the job when the sandbox `thread/start` reports is wider than the one asked
/// for (`requested`, a sandbox mode): a stronger kind, network access, or a writable root
/// outside the working directory. A Codex that reports no sandbox is not checked.
pub(crate) fn check_sandbox(
    sandbox: &Value,
    requested: &str,
    cwd: &Path,
) -> Result<(), RuntimeError> {
    if !sandbox.is_object() {
        return Ok(());
    }
    let rank = |kind: &str| match kind {
        "readOnly" | "read-only" => Some(0),
        "workspaceWrite" | "workspace-write" => Some(1),
        "dangerFullAccess" | "danger-full-access" => Some(2),
        _ => None,
    };
    let allowed = rank(requested).unwrap_or(0);
    if allowed == 2 {
        return Ok(());
    }
    let widened = |detail: String| Err(RuntimeError::SandboxWidened(detail));
    let kind = sandbox["type"].as_str().unwrap_or_default();
    match rank(kind) {
        Some(actual) if actual <= allowed => {}
        _ => {
            return widened(format!(
                "`{requested}` was asked for, Codex reports `{kind}`"
            ));
        }
    }
    if sandbox["networkAccess"] == Value::Bool(true) {
        return widened("network access is enabled".to_owned());
    }
    let cwd_resolved = qarig_platform::paths::resolve(cwd).unwrap_or_else(|_| cwd.to_path_buf());
    let roots = sandbox["writableRoots"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    for root in roots {
        let Some(root) = root.as_str() else {
            return widened(format!("unreadable writable root {root}"));
        };
        let inside = qarig_platform::paths::resolve(Path::new(root))
            .is_ok_and(|root| qarig_platform::paths::is_within(&root, &cwd_resolved));
        if !inside {
            return widened(format!(
                "writable root `{root}` is outside the working directory"
            ));
        }
    }
    Ok(())
}

/// Every MCP server `mcpServerStatus/list` reports, page by page (at most
/// [`MAX_STATUS_PAGES`]).
async fn mcp_server_status(client: &RpcClient) -> Result<Vec<Value>, RuntimeError> {
    let mut listed = Vec::new();
    let mut cursor: Option<String> = None;
    for _ in 0..MAX_STATUS_PAGES {
        let params = match &cursor {
            Some(cursor) => json!({ "cursor": cursor }),
            None => json!({}),
        };
        let page = client
            .request("mcpServerStatus/list", params, START_TIMEOUT)
            .await?;
        let data = page["data"].as_array().ok_or_else(|| {
            RuntimeError::Protocol("`mcpServerStatus/list` returned no `data`".to_owned())
        })?;
        listed.extend(data.iter().cloned());
        cursor = page["nextCursor"].as_str().map(str::to_owned);
        if cursor.is_none() {
            break;
        }
    }
    Ok(listed)
}

/// Whether `mcpServerStatus/list` reports a server switched off for the thread.
fn is_disabled(server: &Value) -> bool {
    server["runtimeStatus"] == "disabled"
}

/// The name of the MCP server through which Codex offers ChatGPT apps
/// (`CODEX_APPS_MCP_SERVER_NAME` in Codex's source).
const APPS_SERVER: &str = "codex_apps";

/// Refuses the job when an MCP server other than the job's own is active. With
/// `user_plugins` the user's own servers and those of their plugins may be, and are
/// returned; the ChatGPT apps server may not.
///
/// `mcpServerStatus/list` also lists servers that are switched off: Codex 0.180 lists
/// every configured server, with a `runtimeStatus` of `disabled` for a thread's switched
/// off ones and none at all without a thread. A listed server is therefore active unless
/// its `runtimeStatus` is `disabled` or this Codex's effective configuration
/// (`config/read` from the job's working directory, the `-c` overrides that switched the
/// user's servers off included) says `enabled = false`; Codex starts no such server.
/// When the configuration cannot be read, every listed server counts.
async fn check_isolation(
    client: &RpcClient,
    listed: &[Value],
    settings: &SessionPlan,
) -> Result<Vec<String>, RuntimeError> {
    let mut extra: Vec<String> = listed
        .iter()
        .filter(|server| !is_disabled(server))
        .filter_map(|server| server["name"].as_str())
        .filter(|name| !settings.mcp_servers.iter().any(|own| own == name))
        .map(str::to_owned)
        .collect();
    if !extra.is_empty() {
        let switched_off = switched_off_servers(client, &settings.cwd).await;
        extra.retain(|name| !switched_off.contains(name));
    }
    extra.sort();
    extra.dedup();
    let refused: Vec<String> = extra
        .iter()
        .filter(|name| !settings.user_plugins || *name == APPS_SERVER)
        .cloned()
        .collect();
    if refused.is_empty() {
        Ok(extra)
    } else {
        Err(RuntimeError::IsolationFailed { active: refused })
    }
}

/// How long `account/read` may take while starting; the billing mode is left out when
/// Codex does not answer in time.
const ACCOUNT_TIMEOUT: Duration = Duration::from_secs(10);

/// The session's billing mode from `account/read` (the account's e-mail address is not
/// looked at); `None` when Codex does not say.
async fn account_billing(client: &RpcClient) -> Option<BillingMode> {
    let answer = client
        .request(
            "account/read",
            json!({ "refreshToken": false }),
            ACCOUNT_TIMEOUT,
        )
        .await
        .ok()?;
    let (_, billing) = super::account_state(&answer);
    (billing != BillingMode::Unknown).then_some(billing)
}

/// The most tool names reported per MCP server.
const MAX_REPORTED_TOOLS: usize = 256;

/// What the session reports once it is established and isolated: the CLI version and
/// the model `thread/start` reported, the billing mode, the active MCP servers (the
/// job's own and, for an agent with `user_plugins`, `user_servers`; every other listed
/// server is switched off once the isolation check passed), and the report for the environment fingerprint: every server
/// `mcpServerStatus/list` lists with its status and tool names, and the digest of the
/// user's effective configuration the plan was made from (`config/read` while preparing,
/// secrets masked). Codex reports no account id here; it comes with its telemetry.
fn session_details(
    established: &Established,
    settings: &SessionPlan,
    listed: &[Value],
    user_servers: &[String],
    billing: Option<BillingMode>,
) -> SessionDetails {
    let text = |value: &Value| value.as_str().map(str::to_owned);
    let mut servers: Vec<Value> = listed
        .iter()
        .filter_map(|server| {
            let name = server["name"].as_str()?;
            let mut tools: Vec<&str> = server["tools"]
                .as_object()
                .map(|tools| tools.keys().map(String::as_str).collect())
                .unwrap_or_default();
            tools.sort_unstable();
            tools.truncate(MAX_REPORTED_TOOLS);
            Some(json!({
                "name": name,
                "runtimeStatus": server["runtimeStatus"],
                "authStatus": server["authStatus"],
                "tools": tools,
            }))
        })
        .collect();
    servers.sort_by(|a, b| a["name"].as_str().cmp(&b["name"].as_str()));
    let active = listed
        .iter()
        .filter(|server| !is_disabled(server))
        .filter_map(|server| {
            let name = server["name"].as_str()?;
            settings
                .mcp_servers
                .iter()
                .chain(user_servers)
                .any(|active| active == name)
                .then(|| ActiveMcpServer {
                    name: name.to_owned(),
                    status: text(&server["runtimeStatus"]).unwrap_or_else(|| "listed".to_owned()),
                })
        })
        .collect();
    let mut report = serde_json::Map::new();
    report.insert("mcpServers".to_owned(), Value::Array(servers));
    if let Some(digest) = &settings.effective_config_sha256 {
        report.insert("effectiveConfigSha256".to_owned(), json!(digest));
    }
    SessionDetails {
        cli_version: established.version.clone(),
        model: established.model.clone().or_else(|| settings.model.clone()),
        billing,
        active_mcp: Some(active),
        report: Some(report),
        ..SessionDetails::default()
    }
}

/// The MCP servers that this Codex's effective configuration switches off (`enabled =
/// false`), as `config/read` from `cwd` reports them; none when it cannot be read.
async fn switched_off_servers(client: &RpcClient, cwd: &Path) -> HashSet<String> {
    let cwd = qarig_platform::paths::plain(cwd);
    let Ok(answer) = client
        .request(
            "config/read",
            json!({ "cwd": cwd, "includeLayers": false }),
            START_TIMEOUT,
        )
        .await
    else {
        return HashSet::new();
    };
    answer["config"]["mcp_servers"]
        .as_object()
        .map(|servers| {
            servers
                .iter()
                .filter(|(_, server)| server.get("enabled") == Some(&Value::Bool(false)))
                .map(|(name, _)| name.clone())
                .collect()
        })
        .unwrap_or_default()
}

#[async_trait]
impl AgentSession for CodexSession {
    fn session_id(&self) -> &SessionId {
        &self.session.session_id
    }

    fn session_ref(&self) -> SessionRef {
        self.session.clone()
    }

    async fn send(&mut self, prompt: &str) -> Result<(), RuntimeError> {
        if self.client.is_closed() {
            return Err(RuntimeError::SessionEnded);
        }
        if lock(&self.state).current_turn.is_some() {
            return Err(RuntimeError::Protocol(
                "a turn is still running; wait for it to end".to_owned(),
            ));
        }
        let params = self
            .plan
            .turn_start_params(&self.thread_id, prompt, self.turns == 0);
        let result = self
            .client
            .request("turn/start", params, TURN_TIMEOUT)
            .await?;
        self.turns += 1;
        if let Some(id) = result["turn"]["id"].as_str() {
            let mut state = lock(&self.state);
            if state.current_turn.is_none() && !state.finished.contains(id) {
                state.current_turn = Some(id.to_owned());
            }
        }
        Ok(())
    }

    async fn steer(&mut self, id: &str, text: &str) -> Result<Steered, RuntimeError> {
        let Some(turn) = lock(&self.state).current_turn.clone() else {
            return Ok(Steered::TooLate);
        };
        let answer = self
            .client
            .request(
                "turn/steer",
                json!({
                    "threadId": self.thread_id,
                    "expectedTurnId": turn,
                    "input": [{ "type": "text", "text": text }],
                    "clientUserMessageId": id,
                }),
                STEER_TIMEOUT,
            )
            .await;
        match answer {
            Ok(_) => Ok(Steered::Delivered),
            // Codex 0.180: `no active turn to steer`, or another turn's id than expected.
            Err(RuntimeError::Agent(message)) if message.contains("active turn") => {
                Ok(Steered::TooLate)
            }
            Err(e) => Err(e),
        }
    }

    async fn interrupt(&mut self) -> Result<(), RuntimeError> {
        let turn = {
            let mut state = lock(&self.state);
            if state.current_turn.is_some() {
                state.interrupted = true;
            }
            state.current_turn.clone()
        };
        let Some(turn) = turn else {
            return self
                .io
                .events
                .notice(
                    NoticeLevel::Info,
                    "nothing_to_interrupt",
                    "no turn is running",
                )
                .await;
        };
        self.io
            .events
            .emit(SessionEvent::Step(StepDraft {
                node_time: Timestamp::now(),
                source: None,
                parser_version: PARSER_VERSION.to_owned(),
                turn_id: Some(qarig_protocol::ids::TurnId::new(&turn)),
                parent_call_id: None,
                payload: StepPayload::Lifecycle {
                    event: lifecycle::INTERRUPT_SENT.to_owned(),
                    text: None,
                },
            }))
            .await?;
        // Codex answers once the turn has ended, which may take long or never happen: the
        // answer is awaited in the background, so the node's grace period runs from now.
        let answer = self
            .client
            .send_request(
                "turn/interrupt",
                json!({ "threadId": self.thread_id, "turnId": turn }),
                TURN_TIMEOUT,
            )
            .await?;
        let events = self.io.events.clone();
        tokio::spawn(async move {
            match answer.await {
                Ok(_) | Err(RuntimeError::SessionEnded | RuntimeError::NodeGone) => {}
                Err(e) => {
                    let _ = events
                        .notice(
                            NoticeLevel::Warning,
                            "interrupt_failed",
                            format!("`turn/interrupt` failed: {e}"),
                        )
                        .await;
                }
            }
        });
        Ok(())
    }

    async fn on_request(&mut self, request: AgentRequest) -> Result<Decision, RuntimeError> {
        Ok(self.io.approvals.decide(&request))
    }

    async fn dispose(mut self: Box<Self>, grace: Duration) -> Result<SessionExit, RuntimeError> {
        let interrupted = {
            let mut state = lock(&self.state);
            state.disposing = true;
            state.interrupted
        };
        // Codex exits when its input ends, after it flushed its last telemetry batch. The
        // grace period runs from now, whether or not the input could be closed.
        let deadline = tokio::time::Instant::now() + grace;
        self.client
            .close_stdin(grace.min(super::rpc::WRITE_TIMEOUT))
            .await;
        let tree = self.tree.lock().await.take();
        let exit = match tree {
            None => ExitInfo {
                code: None,
                signal: None,
                end: ProcessEnd::Exited,
            },
            Some(mut tree) => {
                // Watches Codex itself: the rest of the tree (commands it started) may
                // outlive it and is ended right after it exits.
                let graceful = loop {
                    if let Some(status) = tree.root_try_wait()? {
                        break Some(status);
                    }
                    if tokio::time::Instant::now() >= deadline {
                        break None;
                    }
                    tokio::time::sleep(POLL).await;
                };
                match graceful {
                    Some(status) => {
                        if tree.descendants_alive().unwrap_or(true) {
                            self.tree_killed_step(
                                "Codex exited; the processes it left running were ended".to_owned(),
                            )
                            .await;
                        }
                        tree.kill_tree(KILL_TIMEOUT).await?;
                        let end = if interrupted {
                            ProcessEnd::Interrupted
                        } else {
                            ProcessEnd::Exited
                        };
                        exit_info(status, end)
                    }
                    None => {
                        self.tree_killed_step(format!(
                            "Codex did not exit within {} ms of its input closing",
                            grace.as_millis()
                        ))
                        .await;
                        let status = tree.kill_tree(KILL_TIMEOUT).await?;
                        exit_info(status, ProcessEnd::Killed)
                    }
                }
            }
        };
        if let Some(mut pump) = self.pump.take()
            && tokio::time::timeout(PUMP_DRAIN, &mut pump).await.is_err()
        {
            pump.abort();
        }
        self.io.archive.sync()?;
        Ok(SessionExit { exit })
    }
}

impl CodexSession {
    /// Records that the node ended Codex's process tree, and why.
    async fn tree_killed_step(&self, text: String) {
        let _ = self
            .io
            .events
            .emit(SessionEvent::Step(StepDraft {
                node_time: Timestamp::now(),
                source: None,
                parser_version: PARSER_VERSION.to_owned(),
                turn_id: None,
                parent_call_id: None,
                payload: StepPayload::Lifecycle {
                    event: lifecycle::PROCESS_TREE_KILLED.to_owned(),
                    text: Some(text),
                },
            }))
            .await;
    }
}

/// Reads what Codex sends while the session runs.
struct Pump {
    client: Arc<RpcClient>,
    io: SessionIo,
    state: Arc<Mutex<State>>,
    tree: SharedTree,
    stderr: Stderr,
    parser: Parser,
}

impl Pump {
    async fn run(mut self, mut incoming: Receiver<Incoming>) {
        let mut poll = tokio::time::interval(ROOT_POLL);
        poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut output_deadline: Option<tokio::time::Instant> = None;
        loop {
            tokio::select! {
                message = incoming.recv() => match message {
                    Some(message) => {
                        if let Err(RuntimeError::NodeGone) = self.handle(message).await {
                            return;
                        }
                    }
                    None => break,
                },
                _ = poll.tick(), if output_deadline.is_none() => {
                    if self.root_exited().await {
                        output_deadline =
                            Some(tokio::time::Instant::now() + OUTPUT_AFTER_EXIT);
                    }
                }
                () = sleep_until_some(output_deadline), if output_deadline.is_some() => {
                    // Codex is gone, but processes it started keep its output open.
                    self.client.close_output();
                    while let Ok(message) = incoming.try_recv() {
                        if let Err(RuntimeError::NodeGone) = self.handle(message).await {
                            return;
                        }
                    }
                    break;
                }
            }
        }
        if !lock(&self.state).disposing {
            let _ = self.report_exit().await;
        }
    }

    /// Whether Codex itself has exited (`false` once the node disposes the session).
    async fn root_exited(&self) -> bool {
        match self.tree.lock().await.as_mut() {
            Some(tree) => matches!(tree.root_try_wait(), Ok(Some(_))),
            None => false,
        }
    }

    async fn handle(&mut self, message: Incoming) -> Result<(), RuntimeError> {
        match message {
            Incoming::Notification {
                method,
                params,
                span,
                at,
            } => {
                for parsed in self.parser.notification(&method, &params) {
                    self.output(parsed, span, at).await?;
                }
                Ok(())
            }
            Incoming::Request {
                id,
                method,
                params,
                span,
                at,
            } => self.answer(id, &method, &params, span, at).await,
            Incoming::Unparsable { error, span, at } => {
                self.step(span, at, None, parse::unparsable_line(&error))
                    .await
            }
        }
    }

    async fn output(
        &mut self,
        parsed: Parsed,
        span: Option<RawSpan>,
        at: Timestamp,
    ) -> Result<(), RuntimeError> {
        match parsed {
            Parsed::Step { turn_id, payload } => {
                self.io
                    .events
                    .emit(SessionEvent::Step(StepDraft {
                        node_time: at,
                        source: span,
                        parser_version: PARSER_VERSION.to_owned(),
                        turn_id,
                        parent_call_id: None,
                        payload,
                    }))
                    .await
            }
            Parsed::Event(event) => self.io.events.emit(event).await,
            Parsed::TurnStarted(id) => {
                let mut state = lock(&self.state);
                if !state.finished.contains(&id) {
                    state.current_turn = Some(id);
                }
                Ok(())
            }
            Parsed::TurnCompleted(id) => {
                let mut state = lock(&self.state);
                if state.current_turn.as_deref() == Some(id.as_str()) {
                    state.current_turn = None;
                }
                state.finished.insert(id);
                Ok(())
            }
        }
    }

    /// Answers a server request from the approval policy, at once, and records the
    /// answer as a step.
    async fn answer(
        &mut self,
        id: Value,
        method: &str,
        params: &Value,
        span: Option<RawSpan>,
        at: Timestamp,
    ) -> Result<(), RuntimeError> {
        let (request, reply) = parse::server_request(method, params, &self.parser);
        let decision = self.io.approvals.decide(&request);
        let sent = match reply.result(&decision) {
            Some(result) => self.client.respond(&id, result).await,
            None => {
                self.client
                    .respond_error(&id, METHOD_NOT_FOUND, "qarig does not handle this request")
                    .await
            }
        };
        // Codex may have exited meanwhile; the exit is reported when its output ends.
        if let Err(e) = sent
            && !matches!(e, RuntimeError::SessionEnded)
        {
            return Err(e);
        }
        let event = if decision.is_allowed() {
            lifecycle::APPROVAL_GRANTED
        } else {
            lifecycle::APPROVAL_DENIED
        };
        let turn_id = params["turnId"]
            .as_str()
            .map(qarig_protocol::ids::TurnId::new);
        self.step(
            span,
            at,
            turn_id,
            StepPayload::Lifecycle {
                event: event.to_owned(),
                text: Some(parse::describe(&request, &decision)),
            },
        )
        .await
    }

    async fn step(
        &self,
        source: Option<RawSpan>,
        at: Timestamp,
        turn_id: Option<qarig_protocol::ids::TurnId>,
        payload: StepPayload,
    ) -> Result<(), RuntimeError> {
        self.io
            .events
            .emit(SessionEvent::Step(StepDraft {
                node_time: at,
                source,
                parser_version: PARSER_VERSION.to_owned(),
                turn_id,
                parent_call_id: None,
                payload,
            }))
            .await
    }

    /// Codex's output ended while the node was not disposing the session: it exited on
    /// its own (a crash, or a configuration error).
    async fn report_exit(&mut self) -> Result<(), RuntimeError> {
        let deadline = tokio::time::Instant::now() + EXIT_STATUS_WAIT;
        let status = loop {
            let polled = match self.tree.lock().await.as_mut() {
                Some(tree) => tree.root_try_wait().ok().flatten(),
                None => break None,
            };
            if polled.is_some() || tokio::time::Instant::now() >= deadline {
                break polled;
            }
            tokio::time::sleep(POLL).await;
        };
        let exit = match status {
            Some(status) => exit_info(status, ProcessEnd::Exited),
            None => ExitInfo {
                code: None,
                signal: None,
                end: ProcessEnd::Exited,
            },
        };
        let during_turn = lock(&self.state).current_turn.clone();
        let mut text = match exit.code {
            Some(code) => format!("Codex exited with code {code}"),
            None => "Codex closed its output".to_owned(),
        };
        if during_turn.is_some() {
            text.push_str(" during a turn");
        }
        let stderr = self.stderr.last_lines().await;
        if !stderr.is_empty() {
            text.push_str(": ");
            text.push_str(&self.io.redactor.redact_str(&stderr));
        }
        self.step(
            None,
            Timestamp::now(),
            during_turn.map(qarig_protocol::ids::TurnId::new),
            StepPayload::Lifecycle {
                event: lifecycle::PROCESS_EXITED.to_owned(),
                text: Some(text),
            },
        )
        .await?;
        self.io.events.emit(SessionEvent::Exited { exit }).await
    }
}

/// Sleeps until `deadline`, or forever without one.
async fn sleep_until_some(deadline: Option<tokio::time::Instant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(deadline).await,
        None => std::future::pending().await,
    }
}

/// [`app_server_calls`] with one request.
pub(crate) async fn app_server_call(
    program: &Path,
    codex_home: Option<&Path>,
    args: Vec<String>,
    method: &'static str,
    params: Value,
) -> Result<Value, RuntimeError> {
    let mut answers = app_server_calls(
        program,
        codex_home,
        args,
        vec![(method, params, PROBE_TIMEOUT)],
    )
    .await?;
    answers
        .pop()
        .unwrap_or_else(|| Err(RuntimeError::Protocol("no answer".to_owned())))
}

/// Starts a short-lived `codex app-server` (no job, no archive), initializes it, makes
/// the requests one after the other, each with its own timeout, and ends it. Used by `detect`, `prepare` and `quota`.
/// One request that fails does not keep the others from being made; the error is that Codex
/// could not be started. Nothing of the answers is logged.
pub(crate) async fn app_server_calls(
    program: &Path,
    codex_home: Option<&Path>,
    args: Vec<String>,
    requests: Vec<(&'static str, Value, Duration)>,
) -> Result<Vec<Result<Value, RuntimeError>>, RuntimeError> {
    let mut command = Command::new(program);
    command
        .args(args)
        .current_dir(std::env::temp_dir())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    if let Some(home) = codex_home {
        command.env(super::CODEX_HOME_ENV_VAR, home);
    }
    let mut tree = ProcessTree::spawn(command)?;
    let (Some(stdin), Some(stdout)) = (tree.take_stdin(), tree.take_stdout()) else {
        return Err(RuntimeError::Protocol(
            "Codex was started without pipes".to_owned(),
        ));
    };
    // Nothing reads what this Codex sends besides answers: closing the channel lets the
    // reader drop it instead of waiting for room.
    let (client, incoming) = RpcClient::start(stdout, stdin, None);
    drop(incoming);
    let result = async {
        initialize(&client, PROBE_TIMEOUT).await?;
        let mut answers = Vec::with_capacity(requests.len());
        for (method, params, timeout) in requests {
            answers.push(client.request(method, params, timeout).await);
        }
        Ok(answers)
    }
    .await;
    client.close_stdin(super::rpc::WRITE_TIMEOUT).await;
    let deadline = tokio::time::Instant::now() + EXIT_STATUS_WAIT;
    while tokio::time::Instant::now() < deadline {
        if matches!(tree.root_try_wait(), Ok(Some(_)) | Err(_)) {
            break;
        }
        tokio::time::sleep(POLL).await;
    }
    let _ = tree.kill_tree(KILL_TIMEOUT).await;
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_sandbox_wider_than_asked_for_is_refused() {
        let work = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let cwd = work.path().join("repo");
        std::fs::create_dir_all(cwd.join("out")).unwrap_or_else(|e| panic!("{e}"));
        let inner = cwd.join("out").to_string_lossy().into_owned();
        let outer = work.path().to_string_lossy().into_owned();
        let check = |sandbox: Value, requested: &str| check_sandbox(&sandbox, requested, &cwd);
        let refused = |result: Result<(), RuntimeError>| {
            matches!(result, Err(RuntimeError::SandboxWidened(_)))
        };

        assert!(check(Value::Null, "workspace-write").is_ok());
        assert!(
            check(
                json!({"type": "workspaceWrite", "writableRoots": [], "networkAccess": false}),
                "workspace-write"
            )
            .is_ok()
        );
        assert!(
            check(
                json!({"type": "workspaceWrite", "writableRoots": [inner]}),
                "workspace-write"
            )
            .is_ok()
        );
        assert!(check(json!({"type": "readOnly"}), "workspace-write").is_ok());
        assert!(
            check(
                json!({"type": "dangerFullAccess", "networkAccess": true}),
                "danger-full-access"
            )
            .is_ok()
        );

        assert!(refused(check(
            json!({"type": "workspaceWrite", "writableRoots": [outer]}),
            "workspace-write"
        )));
        assert!(refused(check(
            json!({"type": "workspaceWrite", "networkAccess": true}),
            "workspace-write"
        )));
        assert!(refused(check(
            json!({"type": "workspaceWrite"}),
            "read-only"
        )));
        assert!(refused(check(
            json!({"type": "dangerFullAccess"}),
            "workspace-write"
        )));
        assert!(refused(check(json!({"type": "somethingNew"}), "read-only")));
    }
}
