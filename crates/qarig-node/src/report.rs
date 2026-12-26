//! The report service: how an agent reports the results of its job's checks, one by one.
//!
//! An MCP server (streamable HTTP, answers as plain JSON) on `127.0.0.1` at any free port.
//! Every attempt of a job with checks gets a URL of its own,
//! `http://127.0.0.1:<port>/report/<token>/mcp` with a random 32-byte token, and the node
//! adds it to the job's MCP servers as [`SERVER_NAME`]. The server runs whether or not
//! telemetry is on.
//!
//! A report is checked at once: what is wrong with it is the tool's answer, so the agent can
//! correct it. The files named as evidence are copied into the job directory
//! (`evidence/<sha256>`) before the answer, and the result is committed to the outbox in the
//! same transaction as the record of its files. From then on neither the end of the agent nor
//! a crash of the node loses it. The files are uploaded in the background
//! ([`crate::executor`]).
//!
//! The token is no secret from other local users: Codex gets the URL on its command line.
//! Whoever reads it can forge reports of this one attempt, nothing else.

use std::collections::{BTreeMap, HashMap};
use std::io::{Read, Write};
use std::net::{Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use axum::Router;
use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, Path as UrlPath, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use qarig_protocol::Sha256Digest;
use qarig_protocol::domain::{
    Baseline, CheckOutcome, CheckSpec, CheckStatus, MAX_CHECK_TITLE_BYTES, MAX_CHECKS,
};
use qarig_protocol::ids::{ArtifactName, CheckId};
use qarig_protocol::node::blob::BlobRef;
use qarig_protocol::node::limits::{
    MAX_EVIDENCE_BYTES, MAX_EVIDENCE_BYTES_PER_ATTEMPT, MAX_EVIDENCE_PER_RESULT, MAX_MESSAGE_BYTES,
    MAX_OBSERVATION_BYTES,
};
use qarig_protocol::node::{CheckEvidence, CheckResultEvent, KnownEvent, QuestionEvent};
use qarig_runtimes::Redactor;
use rusqlite::params;
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;

use crate::context::Context;
use crate::executor::AttemptIds;
use crate::fprint;
use crate::policy;
use crate::store::epoch_i64;

/// The name of the server among the job's MCP servers. An agent definition cannot use it in
/// a job with checks.
pub(crate) const SERVER_NAME: &str = "qarig-report";

/// The tool that reports results.
const REPORT_CHECKS: &str = "report_checks";

/// The directory in a job directory with the copies of the evidence.
pub(crate) const EVIDENCE_DIR_NAME: &str = "evidence";

/// The largest request body.
const MAX_REQUEST_BYTES: usize = 1024 * 1024;

/// How much of a file is copied at a time.
const COPY_CHUNK: u64 = 1024 * 1024;

/// The protocol versions of MCP the server speaks; the first is offered to a client that
/// asks for another.
const MCP_VERSIONS: [&str; 3] = ["2025-06-18", "2025-11-25", "2025-03-26"];

/// What the models read of the server before they look at its tools. Codex shows only this
/// line, so it names the tools.
const INSTRUCTIONS: &str = "Report the result of each check as soon as you have it: \
report_checks {results: [{id, status, observation, evidence}]}. list_checks {} names the checks that have \
no result yet. ask {question, tried}, where offered, asks whoever gave you the job.";

/// The running service.
pub(crate) struct Server {
    addr: SocketAddr,
    sessions: Arc<Sessions>,
    task: Mutex<Option<JoinHandle<()>>>,
}

#[derive(Default)]
struct Sessions(Mutex<HashMap<String, Arc<Session>>>);

impl Sessions {
    fn lock(&self) -> MutexGuard<'_, HashMap<String, Arc<Session>>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl std::fmt::Debug for Server {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Server")
            .field("addr", &self.addr)
            .finish_non_exhaustive()
    }
}

impl Server {
    /// Binds `127.0.0.1` on a free port and serves in a background task.
    pub async fn start() -> std::io::Result<Arc<Self>> {
        let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        let addr = listener.local_addr()?;
        let sessions = Arc::new(Sessions::default());
        let app = Router::new()
            .route("/report/{token}/mcp", post(serve))
            .layer(DefaultBodyLimit::max(MAX_REQUEST_BYTES))
            .with_state(sessions.clone());
        let task = tokio::spawn(async move {
            if let Err(e) = axum::serve(listener, app).await {
                tracing::warn!(error = %e, "the report service stopped");
            }
        });
        tracing::info!(%addr, "report service listening");
        Ok(Arc::new(Self {
            addr,
            sessions,
            task: Mutex::new(Some(task)),
        }))
    }

    /// Opens an attempt's URL. It closes with [`Registration::close`] or when the
    /// registration is dropped.
    pub fn register(&self, setup: Setup) -> Registration {
        let mut bytes = [0u8; 32];
        rand::fill(&mut bytes[..]);
        let token: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
        let (connected, _) = watch::channel(false);
        let (files, new_files) = mpsc::unbounded_channel();
        let session = Arc::new(Session {
            setup,
            connected,
            files,
            state: tokio::sync::Mutex::default(),
        });
        self.sessions.lock().insert(token.clone(), session.clone());
        Registration {
            url: format!("http://{}/report/{token}/mcp", self.addr),
            token,
            session,
            sessions: self.sessions.clone(),
            new_files: Some(new_files),
        }
    }

    /// Stops serving.
    pub fn shutdown(&self) {
        let task = self
            .task
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(task) = task {
            task.abort();
        }
        self.sessions.lock().clear();
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// What the service needs to know of an attempt.
pub(crate) struct Setup {
    pub ctx: Arc<Context>,
    pub ids: AttemptIds,
    pub checks: Vec<CheckSpec>,
    pub working_dir: PathBuf,
    /// Its repository.
    pub place: fprint::Place,
    /// Where the copies of the evidence go.
    pub copies: PathBuf,
    /// Whether evidence may lie outside the working directory (`full-access` jobs, which can
    /// read everything anyway).
    pub anywhere: bool,
    /// How long the agent may wait for an answer; `None`: it cannot ask.
    pub question_wait: Option<Duration>,
}

/// An attempt's side of the service.
struct Session {
    setup: Setup,
    /// Whether the agent has asked for the tools.
    connected: watch::Sender<bool>,
    /// Told when there are files to upload.
    files: mpsc::UnboundedSender<()>,
    /// Requests that change something take it one at a time.
    state: tokio::sync::Mutex<Reported>,
}

#[derive(Default)]
struct Reported {
    /// The latest result of each check.
    latest: BTreeMap<CheckId, CheckOutcome>,
    /// Titles of the checks the agent added, in the order it did.
    added: Vec<(CheckId, String)>,
    reports: u32,
    /// The bytes of evidence taken so far.
    bytes: u64,
    /// How many questions the agent asked.
    questions: u32,
    /// The question without an answer.
    question: Option<u32>,
    /// No question is taken any more: only results are left to report.
    finishing: bool,
    /// The attempt is ending: nothing is taken any more.
    closed: bool,
}

/// An attempt's open URL.
pub(crate) struct Registration {
    url: String,
    token: String,
    session: Arc<Session>,
    sessions: Arc<Sessions>,
    new_files: Option<mpsc::UnboundedReceiver<()>>,
}

impl Registration {
    /// The URL of the MCP server.
    pub fn url(&self) -> &str {
        &self.url
    }

    /// Gets a message whenever there are new files to upload; ends when the URL is closed.
    pub fn new_files(&mut self) -> Option<mpsc::UnboundedReceiver<()>> {
        self.new_files.take()
    }

    /// Returns once the agent has asked for the tools.
    pub async fn connected(&self) {
        let mut connected = self.session.connected.subscribe();
        // The session holds the sender, so this cannot fail before the result.
        let _ = connected.wait_for(|connected| *connected).await;
    }

    /// Whether the agent has asked for the tools.
    pub fn is_connected(&self) -> bool {
        *self.session.connected.borrow()
    }

    /// The question the agent waits for an answer to.
    pub async fn question(&self) -> Option<u32> {
        self.session.state.lock().await.question
    }

    /// The agent got the answer; it may ask again.
    pub async fn answered(&self) {
        self.session.state.lock().await.question = None;
    }

    /// From now on the agent can only report results.
    pub async fn finish(&self) {
        self.session.state.lock().await.finishing = true;
    }

    /// The checks without a result.
    pub async fn missing(&self) -> Vec<CheckId> {
        let state = self.session.state.lock().await;
        self.session.missing(&state)
    }

    /// Closes the URL once the request being handled is done, and returns where every check
    /// stands: those asked for in their order, then those the agent added.
    pub async fn close(self) -> Vec<CheckOutcome> {
        self.sessions.lock().remove(&self.token);
        let mut state = self.session.state.lock().await;
        state.closed = true;
        self.session
            .setup
            .checks
            .iter()
            .map(|check| &check.id)
            .chain(state.added.iter().map(|(id, _)| id))
            .map(|id| {
                state.latest.get(id).cloned().unwrap_or(CheckOutcome {
                    id: id.clone(),
                    status: CheckStatus::NotTested,
                    baseline: None,
                })
            })
            .collect()
    }
}

impl Drop for Registration {
    fn drop(&mut self) {
        self.sessions.lock().remove(&self.token);
    }
}

/// What the agent is told about reporting, added to the job's prompt. `evidence_dir` is
/// where its files should go, when qarig made a place for them.
pub(crate) fn instructions(checks: &[CheckSpec], evidence_dir: Option<&Path>, ask: bool) -> String {
    let mut text = String::from("\n\n---\n# Checks\n\nFind out whether each of these holds:\n\n");
    for check in checks {
        text.push_str(&format!("- {}: {}\n", check.id, check.title));
    }
    text.push_str(
        "\nChecks you can settle within seconds: do them together, in one command where that works, and report them in one \
         call. Before you start on something slow, such as an installation, a build or a long test, report what you have: \
         what is reported stays when the job is cut short.\n\n\
         Report with the tool `report_checks` of the MCP server `qarig-report` (as a JavaScript function: \
         `tools.mcp__qarig_report__report_checks`), with `{\"results\": [...]}`. Each result has:\n\n\
         - `id`: the check, for example the first one above. For something else worth reporting, make up an id and give a \
         `title`.\n\
         - `status`: `passed`, `failed`, `blocked` (the environment kept you from testing it) or `not_tested`.\n\
         - `baseline`, for `failed`: does the version before the change fail too? `passed` (it works there), `failed` (it \
         fails there too) or `not_compared`.\n\
         - `observation`: what you did and saw, in a few sentences.\n\
         - `evidence`: files that show it, as `[{\"path\": \"...\", \"description\": \"what it shows\"}]`: screenshots, logs.\n\n\
         The answer says which results were recorded and what is wrong with the others: correct those and report them \
         again, not the whole list. A later report of the same check replaces the \
         earlier one. `list_checks` names the checks without a result. Checks you do not report count as not tested, \
         whatever your final message says.\n",
    );
    if ask {
        text.push_str(
            "\nIf you cannot go on without a decision or something only the one who gave you this job has, use the tool \
             `ask {question, tried}` of the same server (`tools.mcp__qarig_report__ask`) and end your turn: the answer is \
             your next message. No other tool for asking or messaging a user reaches anybody. What you can find out or \
             decide yourself, do not ask.\n",
        );
    }
    if let Some(dir) = evidence_dir {
        text.push_str(&format!(
            "\nSave screenshots and other evidence in `{}`; git ignores that directory.\n",
            dir.display()
        ));
    }
    text
}

/// Added for a job that has the machine's desktop: somebody may lock the screen meanwhile.
pub(crate) const ON_A_LOCKED_SCREEN: &str = "\nIf the screen gets locked while you work, screenshots and clicks fail. Do not try to \
     unlock it. Report what you have, and the checks that need the screen as `not_tested` with the reason \"the screen is \
     locked\": the job can be continued once somebody has unlocked it.\n";

/// What the agent is asked when it ended with checks unreported.
pub(crate) fn reminder(missing: &[CheckId]) -> String {
    let ids: Vec<&str> = missing.iter().map(CheckId::as_str).collect();
    format!(
        "These checks have no result yet: {}. Report them now in one call of `report_checks`: the result if you have it, \
         otherwise `blocked` or `not_tested` with the reason. Do not test anything further, and do not repeat your report.",
        ids.join(", ")
    )
}

/// Makes `.qarig/evidence/<lease epoch>/` in a worktree of the job's own. A `.gitignore` in
/// `.qarig` hides it from git: from `git status` and `git add`, and from the checks before
/// the worktree is removed.
pub(crate) fn make_evidence_dir(worktree: &Path, ids: AttemptIds) -> std::io::Result<PathBuf> {
    let epoch = ids.epoch.get().to_string();
    crate::files::own_dir(worktree, &[EVIDENCE_DIR_NAME, &epoch])
}

/// `POST /report/{token}/mcp`: one JSON-RPC message.
async fn serve(
    State(sessions): State<Arc<Sessions>>,
    UrlPath(token): UrlPath<String>,
    body: Bytes,
) -> Response {
    let Some(session) = sessions.lock().get(&token).cloned() else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let Ok(message) = serde_json::from_slice::<Value>(&body) else {
        return answer(&Value::Null, Err((-32700, "not JSON".to_owned())));
    };
    let Some(id) = message.get("id").filter(|id| !id.is_null()) else {
        return StatusCode::ACCEPTED.into_response(); // a notification
    };
    let params = &message["params"];
    let result = match message["method"].as_str().unwrap_or_default() {
        "initialize" => {
            let asked = params["protocolVersion"].as_str().unwrap_or_default();
            let version = MCP_VERSIONS
                .iter()
                .find(|v| **v == asked)
                .unwrap_or(&MCP_VERSIONS[0]);
            Ok(json!({
                "protocolVersion": version,
                "capabilities": { "tools": {} },
                "serverInfo": { "name": SERVER_NAME, "version": env!("CARGO_PKG_VERSION") },
                "instructions": INSTRUCTIONS,
            }))
        }
        "ping" => Ok(json!({})),
        "tools/list" => {
            session.connected.send_replace(true);
            Ok(json!({ "tools": tools(session.setup.question_wait.is_some()) }))
        }
        "tools/call" => session
            .call(params["name"].as_str().unwrap_or_default(), &params["arguments"])
            .await
            .map(|(text, is_error)| {
                json!({ "content": [{ "type": "text", "text": text }], "isError": is_error })
            }),
        method => Err((-32601, format!("no method `{method}`"))),
    };
    answer(id, result)
}

fn answer(id: &Value, result: Result<Value, (i32, String)>) -> Response {
    let body = match result {
        Ok(result) => json!({ "jsonrpc": "2.0", "id": id, "result": result }),
        Err((code, message)) => {
            json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } })
        }
    };
    axum::Json(body).into_response()
}

fn tools(ask: bool) -> Value {
    let mut tools = json!([
        {
            "name": REPORT_CHECKS,
            "title": "Report the results of checks",
            "description": "Report the results you have, one or several at once. Each is recorded on its own. Reporting a check again replaces its earlier result.",
            "inputSchema": {
                "type": "object",
                "additionalProperties": false,
                "required": ["results"],
                "properties": { "results": { "type": "array", "minItems": 1, "maxItems": MAX_CHECKS, "items": {
                "type": "object",
                "additionalProperties": false,
                "required": ["id", "status", "observation"],
                "properties": {
                    "id": { "type": "string", "description": "The check's id." },
                    "title": { "type": "string", "description": "Only for something that was not asked for: what has to hold." },
                    "status": { "type": "string", "enum": ["passed", "failed", "blocked", "not_tested"] },
                    "baseline": { "type": "string", "enum": ["passed", "failed", "not_compared"], "description": "For a failed check: how the version before the change does." },
                    "observation": { "type": "string", "description": "What you did and saw." },
                    "evidence": {
                        "type": "array",
                        "maxItems": MAX_EVIDENCE_PER_RESULT,
                        "description": "Files that show it: screenshots, logs.",
                        "items": {
                            "type": "object",
                            "additionalProperties": false,
                            "required": ["path", "description"],
                            "properties": {
                                "path": { "type": "string" },
                                "description": { "type": "string", "description": "What the file shows." }
                            }
                        }
                    }
                } } } }
            }
        },
        {
            "name": "list_checks",
            "title": "List the checks",
            "description": "List the checks with their latest results.",
            "annotations": { "readOnlyHint": true },
            "inputSchema": { "type": "object", "additionalProperties": false, "properties": {} }
        }
    ]);
    if let Some(list) = tools.as_array_mut().filter(|_| ask) {
        list.push(json!({
            "name": "ask",
            "title": "Ask whoever gave you this job",
            "description": "Ask when you cannot go on without a decision or something only they have. End your turn right after: the answer is your next message.",
            "inputSchema": {
                "type": "object",
                "additionalProperties": false,
                "required": ["question", "tried"],
                "properties": {
                    "question": { "type": "string", "description": "What you need to know, with the choices you see." },
                    "tried": { "type": "string", "description": "What you found out and tried already." }
                }
            }
        }));
    }
    tools
}

/// One of the `results` of `report_checks`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ReportArgs {
    id: CheckId,
    #[serde(default)]
    title: Option<String>,
    status: CheckStatus,
    #[serde(default)]
    baseline: Option<Baseline>,
    observation: String,
    #[serde(default)]
    evidence: Vec<EvidenceArgs>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct EvidenceArgs {
    path: String,
    description: String,
}

/// The arguments of `ask`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct AskArgs {
    question: String,
    tried: String,
}

/// A copied file.
struct Copied {
    sha256: Sha256Digest,
    size: u64,
}

impl Session {
    fn missing(&self, state: &Reported) -> Vec<CheckId> {
        self.setup
            .checks
            .iter()
            .filter(|check| !state.latest.contains_key(&check.id))
            .map(|check| check.id.clone())
            .collect()
    }

    /// Runs a tool: its answer, and whether that is an error the model should read.
    async fn call(&self, tool: &str, args: &Value) -> Result<(String, bool), (i32, String)> {
        match tool {
            REPORT_CHECKS => Ok(self.report_all(args).await),
            "list_checks" => Ok((self.list().await, false)),
            "ask" if self.setup.question_wait.is_some() => Ok(match self.ask(args).await {
                Ok(text) => (text, false),
                Err(problem) => (problem, true),
            }),
            _ => Err((-32602, format!("no tool `{tool}`"))),
        }
    }

    async fn list(&self) -> String {
        let state = self.state.lock().await;
        let asked = self
            .setup
            .checks
            .iter()
            .map(|check| (&check.id, check.title.as_str()));
        let added = state.added.iter().map(|(id, title)| (id, title.as_str()));
        asked
            .chain(added)
            .map(|(id, title)| {
                let result = state
                    .latest
                    .get(id)
                    .map_or("no result yet", |o| status_name(o.status));
                format!("{id}: {result}. {title}\n")
            })
            .collect()
    }

    /// Takes a question. The agent waits only once its turn is over, so that no tool call has
    /// to stay open for half an hour.
    async fn ask(&self, args: &Value) -> Result<String, String> {
        let args: AskArgs =
            serde_json::from_value(args.clone()).map_err(|e| format!("Not asked: {e}."))?;
        let (question, tried) = (args.question.trim(), args.tried.trim());
        if question.is_empty()
            || question.len() > MAX_MESSAGE_BYTES
            || tried.len() > MAX_MESSAGE_BYTES
        {
            return Err(format!(
                "Not asked: `question` must have 1 to {MAX_MESSAGE_BYTES} bytes, `tried` at most as many."
            ));
        }
        let ids = self.setup.ids;
        let ctx = &self.setup.ctx;
        let mut state = self.state.lock().await;
        if state.closed || state.finishing {
            return Err("Not asked: the job is ending. Report what you have.".to_owned());
        }
        if state.question.is_some() {
            return Err(
                "Not asked: your earlier question has no answer yet. End your turn now; the answer is your next message."
                    .to_owned(),
            );
        }
        let number = state.questions + 1;
        let event = KnownEvent::Question(QuestionEvent {
            job: ids.job,
            attempt: ids.attempt,
            lease_epoch: ids.epoch,
            question: number,
            text: question.to_owned(),
            tried: (!tried.is_empty()).then(|| tried.to_owned()),
        });
        ctx.events.flush().await;
        if let Err(e) = ctx.store.append(vec![event.into()]) {
            tracing::error!(error = %e, "cannot record a question");
            return Err("Not asked: the machine could not save it. Try again.".to_owned());
        }
        state.questions = number;
        state.question = Some(number);
        let minutes = self
            .setup
            .question_wait
            .unwrap_or_default()
            .as_secs()
            .div_ceil(60);
        Ok(format!(
            "Asked. End your turn now, without doing anything else: the answer is your next message. \
             If nobody answers within {minutes} minutes, the job ends."
        ))
    }

    /// Records the results one after the other; one that is wrong does not keep the others from
    /// being recorded. The answer names each, and is an error when none was recorded.
    async fn report_all(&self, args: &Value) -> (String, bool) {
        let results = match args["results"].as_array() {
            Some(results) if !results.is_empty() && results.len() <= MAX_CHECKS => results,
            _ => {
                return (
                    format!("Not recorded: `results` must have 1 to {MAX_CHECKS} entries."),
                    true,
                );
            }
        };
        let mut state = self.state.lock().await;
        if state.closed {
            return ("Not recorded: the job is ending.".to_owned(), true);
        }
        // The agent runs by now. It must not choose what git runs outside its sandbox. Asked
        // once: in a large repository this takes seconds.
        let count = self.setup.place.is_worktree() || self.setup.anywhere;
        let git = fprint::git_state(&self.setup.place, count).await;
        let mut lines = Vec::with_capacity(results.len() + 1);
        let mut recorded = 0;
        for result in results {
            match self.report(result, git.as_ref(), &mut state).await {
                Ok(line) => {
                    recorded += 1;
                    lines.push(line);
                }
                Err(problem) => {
                    let id = result["id"].as_str().unwrap_or("a result without `id`");
                    // Wherever the text is long, what went wrong comes first.
                    lines.insert(0, format!("{id}: {problem}"));
                }
            }
        }
        let missing = self.missing(&state);
        lines.push(if missing.is_empty() {
            "Every check has a result.".to_owned()
        } else {
            let ids: Vec<&str> = missing.iter().map(CheckId::as_str).collect();
            format!("Without a result: {}.", ids.join(", "))
        });
        (lines.join("\n"), recorded == 0)
    }

    /// Checks a result, copies its evidence, commits it. The error is for the agent.
    async fn report(
        &self,
        args: &Value,
        git: Option<&Value>,
        state: &mut Reported,
    ) -> Result<String, String> {
        let args: ReportArgs =
            serde_json::from_value(args.clone()).map_err(|e| format!("Not recorded: {e}."))?;
        let ids = self.setup.ids;
        let ctx = &self.setup.ctx;
        let known = |id: &CheckId| self.setup.checks.iter().any(|check| check.id == *id);
        let title = if known(&args.id) || state.added.iter().any(|(id, _)| *id == args.id) {
            None
        } else {
            // On one line, like the titles of a dispatcher in the lists they are shown in.
            let title = args.title.as_deref().unwrap_or_default();
            let title = title.split_whitespace().collect::<Vec<_>>().join(" ");
            if title.is_empty() {
                let asked: Vec<&str> = self.setup.checks.iter().map(|c| c.id.as_str()).collect();
                return Err(format!(
                    "Not recorded: there is no check `{}`. The checks are {}. To add one, give it a title.",
                    args.id,
                    asked.join(", ")
                ));
            }
            if title.len() > MAX_CHECK_TITLE_BYTES {
                return Err(format!(
                    "Not recorded: the title is longer than {MAX_CHECK_TITLE_BYTES} bytes."
                ));
            }
            if self.setup.checks.len() + state.added.len() >= MAX_CHECKS {
                return Err(format!(
                    "Not recorded: a job has at most {MAX_CHECKS} checks."
                ));
            }
            Some(title)
        };
        let observation = args.observation.trim();
        if observation.is_empty() || observation.len() > MAX_OBSERVATION_BYTES {
            return Err(format!(
                "Not recorded: say in `observation` what you did and saw, in at most {MAX_OBSERVATION_BYTES} bytes."
            ));
        }
        if args.status == CheckStatus::Failed && args.baseline.is_none() {
            return Err(
                "Not recorded: for a failed check, say in `baseline` whether the version before the change fails too: \
                 `passed`, `failed` or `not_compared`."
                    .to_owned(),
            );
        }
        if args.evidence.len() > MAX_EVIDENCE_PER_RESULT {
            return Err(format!(
                "Not recorded: at most {MAX_EVIDENCE_PER_RESULT} files per result."
            ));
        }
        let mut evidence = Vec::with_capacity(args.evidence.len());
        let mut bytes = state.bytes;
        for file in &args.evidence {
            let copied = self.take_file(file, &mut bytes).await?;
            evidence.push(copied);
        }
        let number = |key: &str| git.and_then(|g| g[key].as_u64());
        let report = state.reports + 1;
        let outcome = CheckOutcome {
            id: args.id.clone(),
            status: args.status,
            baseline: args.baseline.filter(|_| args.status == CheckStatus::Failed),
        };
        let event = KnownEvent::CheckResult(CheckResultEvent {
            job: ids.job,
            attempt: ids.attempt,
            lease_epoch: ids.epoch,
            report,
            check: args.id.clone(),
            title: title.clone(),
            status: outcome.status,
            baseline: outcome.baseline,
            observation: observation.to_owned(),
            evidence: evidence.clone(),
            commit: git.and_then(|g| g["commit"].as_str()).map(str::to_owned),
            changed_files: number("changed").map(|n| n + number("untracked").unwrap_or(0) > 0),
        });
        // After what the agent did before it reported.
        ctx.events.flush().await;
        let committed = ctx.store.commit(vec![event.into()], |tx, _| {
            for file in &evidence {
                tx.execute(
                    "INSERT INTO evidence (lease_epoch, sha256, name, media_type, size)
                     VALUES (?1, ?2, ?3, ?4, ?5) ON CONFLICT DO NOTHING",
                    params![
                        epoch_i64(ids.epoch),
                        file.blob.sha256.to_hex(),
                        file.name.as_str(),
                        file.blob.media_type,
                        i64::try_from(file.blob.size).unwrap_or(i64::MAX)
                    ],
                )?;
            }
            if !evidence.is_empty() {
                tx.execute(
                    "UPDATE job_dirs SET evidence_state = 'pending' WHERE lease_epoch = ?1",
                    [epoch_i64(ids.epoch)],
                )?;
            }
            Ok(())
        });
        if let Err(e) = committed {
            tracing::error!(error = %e, "cannot record a check result");
            return Err("Not recorded: the machine could not save it. Try again.".to_owned());
        }
        if let Some(title) = title {
            state.added.push((args.id.clone(), title));
        }
        state.latest.insert(args.id.clone(), outcome);
        state.reports = report;
        state.bytes = bytes;
        if !evidence.is_empty() {
            let _ = self.files.send(());
        }
        Ok(format!(
            "Recorded {}: {}.",
            args.id,
            status_name(args.status)
        ))
    }

    /// Copies a file shown as evidence into the job directory.
    async fn take_file(
        &self,
        file: &EvidenceArgs,
        total: &mut u64,
    ) -> Result<CheckEvidence, String> {
        let shown = &file.path;
        let refused = |why: &str| format!("Not recorded: the evidence `{shown}` {why}.");
        let description = file.description.trim();
        if description.is_empty() || description.len() > MAX_OBSERVATION_BYTES {
            return Err(refused(&format!(
                "needs a description of at most {MAX_OBSERVATION_BYTES} bytes: what does it show?"
            )));
        }
        let ctx = &self.setup.ctx;
        let path = self.setup.working_dir.join(shown);
        // Not even looked at: the node would log in to the other machine with its user's account.
        if !self.setup.anywhere && names_another_machine(&path) {
            return Err(refused("must lie in the working directory"));
        }
        // Links are followed first, so none leads to a file that is kept from agents.
        let resolved = tokio::task::spawn_blocking(move || {
            let path = std::fs::canonicalize(&path)?;
            let path = qarig_platform::paths::resolve(&path)?;
            let is_file = path.is_file();
            Ok::<_, std::io::Error>((path, is_file))
        })
        .await
        .map_err(|e| refused(&format!("cannot be read: {e}")))?;
        let (path, is_file) = match resolved {
            Ok(found) => found,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Err(refused("does not exist"));
            }
            Err(e) => return Err(refused(&format!("cannot be read: {e}"))),
        };
        if !is_file {
            return Err(refused("is not a file"));
        }
        if policy::is_protected(&ctx.data_dir, &ctx.worktrees.root, &path) {
            return Err(refused(
                "lies in a directory that holds an agent's or qarig's configuration",
            ));
        }
        let inside = qarig_platform::paths::resolve(&self.setup.working_dir)
            .is_ok_and(|dir| qarig_platform::paths::is_within(&path, &dir));
        if !inside && !self.setup.anywhere {
            return Err(refused("must lie in the working directory"));
        }
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .and_then(|n| n.parse::<ArtifactName>().ok())
            .ok_or_else(|| refused("has a name that cannot be used"))?;
        if ctx.disk_low(&ctx.data_dir) {
            return Err(refused(
                "cannot be copied: this machine's disk is almost full. Report without files",
            ));
        }
        let room = MAX_EVIDENCE_BYTES_PER_ATTEMPT.saturating_sub(*total);
        let copies = self.setup.copies.clone();
        let redactor = ctx.redactor().clone();
        let source = path.clone();
        let copied = tokio::task::spawn_blocking(move || copy(&source, &copies, room, &redactor))
            .await
            .map_err(|e| refused(&format!("cannot be copied: {e}")))?
            .map_err(|e| refused(&e.to_string()))?;
        *total += copied.size;
        Ok(CheckEvidence {
            description: description.to_owned(),
            blob: BlobRef {
                sha256: copied.sha256,
                size: copied.size,
                media_type: media_type(name.as_str()).map(str::to_owned),
            },
            name,
        })
    }
}

fn status_name(status: CheckStatus) -> &'static str {
    match status {
        CheckStatus::Passed => "passed",
        CheckStatus::Failed => "failed",
        CheckStatus::Blocked => "blocked",
        CheckStatus::NotTested => "not tested",
    }
}

fn media_type(name: &str) -> Option<&'static str> {
    let extension = name.rsplit_once('.')?.1.to_ascii_lowercase();
    Some(match extension.as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "webp" => "image/webp",
        "gif" => "image/gif",
        "txt" | "log" | "md" | "csv" | "yaml" | "yml" | "toml" => "text/plain",
        "json" | "har" => "application/json",
        "html" | "htm" => "text/html",
        "zip" => "application/zip",
        "mp4" => "video/mp4",
        _ => return None,
    })
}

/// Whether a path leads to a network share or a device (Windows).
pub(crate) fn names_another_machine(path: &Path) -> bool {
    use std::path::{Component, Prefix};
    matches!(
        path.components().next(),
        Some(Component::Prefix(prefix))
            if !matches!(prefix.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_))
    )
}

/// Copies `source` to `copies/<sha256>` with the known secrets masked, whatever kind of file it
/// is: a log need not be valid UTF-8, and Windows writes some as UTF-16.
fn copy(source: &Path, copies: &Path, room: u64, redactor: &Redactor) -> std::io::Result<Copied> {
    let too_large = |limit: u64, what: &str| {
        std::io::Error::other(format!("is too large: {what} may have {} MiB", limit >> 20))
    };
    std::fs::create_dir_all(copies)?;
    let input = std::fs::File::open(source)?;
    let meta = input.metadata()?;
    if !meta.is_file() {
        return Err(std::io::Error::other("is not a file"));
    }
    let size = meta.len();
    if size > MAX_EVIDENCE_BYTES {
        return Err(too_large(MAX_EVIDENCE_BYTES, "one file"));
    }
    if size > room {
        return Err(too_large(
            MAX_EVIDENCE_BYTES_PER_ATTEMPT,
            "all evidence of a job together",
        ));
    }
    let mut hash = Sha256::new();
    let mut written = 0u64;
    let mut temporary = tempfile_in(copies)?;
    // A secret may lie across two reads: the end of each is looked at again with the next.
    let overlap = redactor.longest().saturating_sub(1);
    let mut pending: Vec<u8> = Vec::new();
    // Not more than was allowed, should the file grow meanwhile.
    let mut input = input.take(size);
    loop {
        let n = (&mut input).take(COPY_CHUNK).read_to_end(&mut pending)?;
        if let std::borrow::Cow::Owned(masked) = redactor.redact(&pending) {
            pending = masked;
        }
        let done = if n == 0 {
            pending.len()
        } else {
            pending.len().saturating_sub(overlap)
        };
        hash.update(&pending[..done]);
        written += done as u64;
        temporary.1.write_all(&pending[..done])?;
        pending.drain(..done);
        if n == 0 {
            break;
        }
    }
    temporary.1.sync_all()?;
    drop(temporary.1);
    let sha256 = Sha256Digest::from_bytes(hash.finalize().into());
    std::fs::rename(&temporary.0, copies.join(sha256.to_hex()))?;
    Ok(Copied {
        sha256,
        size: written,
    })
}

/// A new file in `dir` that is renamed once it is complete.
fn tempfile_in(dir: &Path) -> std::io::Result<(PathBuf, std::fs::File)> {
    let path = dir.join(format!("{}.part", uuid::Uuid::new_v4().simple()));
    let file = std::fs::File::create_new(&path)?;
    Ok((path, file))
}

#[cfg(test)]
mod tests;
