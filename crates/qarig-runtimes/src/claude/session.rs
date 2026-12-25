//! A running `claude -p` session: the process tree, stream-json on its stdin and stdout,
//! the interrupt control request, and ending it.
//!
//! - A reader task archives every stdout line byte for byte as it arrives and hands it to
//!   the pump; another archives stderr and keeps its last lines for error messages.
//! - Right after the start the session reports what it knows of itself (`SessionInfo`:
//!   the CLI version and the billing mode `prepare` detected).
//! - The pump parses lines ([`super::parse`]) into events, answers control requests the
//!   CLI sends (none are expected: permissions come from the mode and the allow-list) with
//!   an error, and reports and checks `system/init` whenever it arrives: a permission mode other than
//!   the one asked for, or an MCP server that is not the job's, interrupts the turn and
//!   ends it as [`TurnStatus::IsolationFailed`] (outcome `infra_error`). The prompt is not
//!   held back until `init`: the documentation does not say whether `init` comes before
//!   the first prompt.
//! - When Claude Code exits without the node disposing the session, the pump reports
//!   [`SessionEvent::Exited`]; the exit is watched on the root process, since processes it
//!   started may keep its output open.
//! - The interrupt is the control request of the Agent SDK's declarations
//!   (`{"type":"control_request","request_id":…,"request":{"subtype":"interrupt"}}`); the
//!   turn then ends with an `error_during_execution` result. `dispose` closes stdin (Claude
//!   Code exits when its input ends, after flushing its telemetry), waits for the grace
//!   period and ends the whole tree, so a turn ends even when the interrupt does not work.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use qarig_platform::{PlatformError, ProcessTree};
use qarig_protocol::Timestamp;
use qarig_protocol::domain::RuntimeId;
use qarig_protocol::ids::SessionId;
use qarig_protocol::node::{ExitInfo, NoticeLevel, ProcessEnd};
use qarig_protocol::steps::{RawSpan, StepPayload, lifecycle};
use qarig_protocol::usage::RateLimitSnapshot;
use serde_json::{Value, json};
use tokio::io::{AsyncWriteExt, BufReader};
use tokio::process::{ChildStdin, ChildStdout};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use super::args::SessionPlan;
use super::parse::{self, InitProblem, PARSER_VERSION, Parsed, Parser};
use crate::RuntimeError;
use crate::approval::{AgentRequest, Decision};
use crate::archive::{Direction, RawArchive};
use crate::io::{
    SessionDetails, SessionEvent, SessionExit, SessionIo, StepDraft, TurnEnd, TurnStatus,
    exit_info, process_identity,
};
use crate::lines::read_line;
use crate::plan::LaunchPlan;
use crate::runtime::{AgentSession, SessionRef, Steered};
use crate::stderr::Stderr;

/// How long one write to Claude Code's stdin may take; an agent that stopped reading is
/// treated as gone, so that nothing waits on it, least of all a stop.
const WRITE_TIMEOUT: Duration = Duration::from_secs(5);
/// How long ending a process tree may take before it is reported as still running.
const KILL_TIMEOUT: Duration = Duration::from_secs(10);
/// How long to wait for the exit status after Claude Code's output ended.
const EXIT_STATUS_WAIT: Duration = Duration::from_secs(2);
/// How long `dispose` lets the pump finish the lines Claude Code wrote before it exited.
const PUMP_DRAIN: Duration = Duration::from_secs(2);
/// How often a process is polled while waiting for it.
const POLL: Duration = Duration::from_millis(25);
/// How often the pump checks whether Claude Code itself has exited.
const ROOT_POLL: Duration = Duration::from_millis(200);
/// How long Claude Code's output may stay open after it exited: processes it started
/// inherit it and may keep it open.
const OUTPUT_AFTER_EXIT: Duration = Duration::from_secs(2);
/// How many lines from Claude Code may wait for the pump; when full, the reader stops
/// reading, which holds Claude Code back through its output pipe.
const LINE_CAPACITY: usize = 1024;

type SharedTree = Arc<tokio::sync::Mutex<Option<ProcessTree>>>;
type Latest = Arc<Mutex<std::collections::BTreeMap<String, RateLimitSnapshot>>>;

/// What the session, its pump and `interrupt` share.
#[derive(Debug, Default)]
struct State {
    /// A prompt was sent and its turn has not ended.
    turn_running: bool,
    /// The current turn's end was reported (a later result of it is dropped).
    turn_ended: bool,
    /// An interrupt was sent.
    interrupted: bool,
    /// An interrupt was sent that the parser has not been told about yet.
    interrupt_unparsed: bool,
    /// Why `system/init` showed the job does not run as asked.
    problem: Option<InitProblem>,
    /// The node is disposing the session (then an exit is expected).
    disposing: bool,
    /// Messages written while a turn ran that Claude Code has not said it read.
    unread: Vec<String>,
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Claude Code's stdin. Writes are serialised by the lock, which also orders the prompt
/// and an interrupt sent because of `system/init`.
struct Writer {
    stdin: tokio::sync::Mutex<Option<ChildStdin>>,
    archive: RawArchive,
    next_request: AtomicU64,
}

impl Writer {
    /// Writes one stream-json line through `stdin` (the locked input), archived first.
    async fn write(
        &self,
        stdin: &mut Option<ChildStdin>,
        message: &Value,
    ) -> Result<(), RuntimeError> {
        let mut line = serde_json::to_vec(message)
            .map_err(|e| RuntimeError::Protocol(format!("cannot encode a message: {e}")))?;
        let Some(pipe) = stdin.as_mut() else {
            return Err(RuntimeError::SessionEnded);
        };
        self.archive.append(Direction::Sent, &line)?;
        line.push(b'\n');
        let written = tokio::time::timeout(WRITE_TIMEOUT, async {
            pipe.write_all(&line).await?;
            pipe.flush().await
        })
        .await;
        match written {
            Ok(Ok(())) => Ok(()),
            Ok(Err(e)) => Err(match e.kind() {
                std::io::ErrorKind::BrokenPipe | std::io::ErrorKind::ConnectionReset => {
                    RuntimeError::SessionEnded
                }
                _ => RuntimeError::AgentIo(e),
            }),
            // A partly written line leaves the stream unusable: the input is closed.
            Err(_) => {
                *stdin = None;
                Err(RuntimeError::SessionEnded)
            }
        }
    }

    /// The interrupt control request with a request id of its own.
    fn interrupt_request(&self) -> Value {
        let n = self.next_request.fetch_add(1, Ordering::Relaxed);
        json!({
            "type": "control_request",
            "request_id": format!("qarig-interrupt-{n}"),
            "request": { "subtype": "interrupt" }
        })
    }

    /// Closes stdin, giving up after `timeout` (a write blocked on an agent that stopped
    /// reading holds it); the caller ends the process tree anyway.
    async fn close(&self, timeout: Duration) {
        let _ = tokio::time::timeout(timeout, async {
            let stdin = self.stdin.lock().await.take();
            if let Some(mut stdin) = stdin {
                let _ = stdin.shutdown().await;
            }
        })
        .await;
    }
}

/// A Claude Code session ([`AgentSession`]).
pub(crate) struct ClaudeSession {
    writer: Arc<Writer>,
    tree: SharedTree,
    state: Arc<Mutex<State>>,
    pump: Option<JoinHandle<()>>,
    reader: Arc<Mutex<Option<JoinHandle<()>>>>,
    session: SessionRef,
    io: SessionIo,
}

impl std::fmt::Debug for ClaudeSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ClaudeSession")
            .field("session", &self.session)
            .finish_non_exhaustive()
    }
}

impl Drop for ClaudeSession {
    fn drop(&mut self) {
        // The pump holds the process tree; without it the tree is dropped and ended.
        if let Some(pump) = self.pump.take() {
            pump.abort();
        }
        if let Some(reader) = lock(&self.reader).take() {
            reader.abort();
        }
    }
}

/// Spawns Claude Code from a resolved plan. Returns once it runs: the session id is
/// chosen up front (`--session-id`), so nothing has to be waited for.
pub(crate) async fn start(
    plan: LaunchPlan,
    io: SessionIo,
    latest: Latest,
) -> Result<ClaudeSession, RuntimeError> {
    let settings = SessionPlan::from_plan(&plan)?;
    let mut tree =
        ProcessTree::spawn(plan.command()?).map_err(|e| explain_spawn(&plan.program, e))?;
    if let Some(crate::plan::EnvValue::Literal(marker)) =
        plan.env.get(qarig_platform::ATTEMPT_MARKER_ENV_VAR)
    {
        tree = tree.with_marker(qarig_platform::AttemptMarker::from_value(marker.clone()));
    }
    let identity = tree.identity();
    let (Some(stdin), Some(stdout), Some(stderr)) =
        (tree.take_stdin(), tree.take_stdout(), tree.take_stderr())
    else {
        let _ = tree.kill_tree(KILL_TIMEOUT).await;
        return Err(RuntimeError::Protocol(
            "Claude Code was started without pipes".to_owned(),
        ));
    };
    let session_id = SessionId::new(&settings.session_id);
    let announced = async {
        io.events
            .emit(SessionEvent::Spawned {
                process: process_identity(identity),
            })
            .await?;
        // A copy's id is in its first message.
        if !settings.fork {
            io.events
                .emit(SessionEvent::SessionStarted {
                    session_id: session_id.clone(),
                    runtime_version: settings.version.clone(),
                    transcript: None,
                })
                .await?;
        }
        // What is known before `system/init`, which may come only after the prompt (or
        // never, if Claude Code fails first).
        io.events
            .emit(SessionEvent::SessionInfo(SessionDetails {
                cli_version: settings.version.clone(),
                billing: settings.billing_mode(),
                ..SessionDetails::default()
            }))
            .await
    }
    .await;
    if let Err(e) = announced {
        let _ = tree.kill_tree(KILL_TIMEOUT).await;
        return Err(e);
    }

    let tree: SharedTree = Arc::new(tokio::sync::Mutex::new(Some(tree)));
    let writer = Arc::new(Writer {
        stdin: tokio::sync::Mutex::new(Some(stdin)),
        archive: io.archive.clone(),
        next_request: AtomicU64::new(1),
    });
    let state = Arc::new(Mutex::new(State::default()));
    let stderr = Stderr::read(stderr, io.archive.clone());
    let (lines, incoming) = mpsc::channel(LINE_CAPACITY);
    let reader = Arc::new(Mutex::new(Some(tokio::spawn(read_stdout(
        stdout,
        io.archive.clone(),
        lines,
    )))));
    let pump = Pump {
        io: io.clone(),
        writer: Arc::clone(&writer),
        state: Arc::clone(&state),
        tree: Arc::clone(&tree),
        reader: Arc::clone(&reader),
        parser: Parser::new(
            session_id.clone(),
            settings.cwd.clone(),
            settings.model.clone(),
            settings.verdict,
        )
        .copied(settings.fork_usage),
        unannounced: settings.fork,
        settings: settings.clone(),
        stderr,
        latest,
    };
    let pump = tokio::spawn(pump.run(incoming));
    Ok(ClaudeSession {
        session: SessionRef {
            runtime: RuntimeId::ClaudeCode,
            job: settings.job,
            attempt: settings.attempt,
            lease_epoch: settings.lease_epoch,
            session_id,
            job_dir: settings.job_dir.clone(),
            working_dir: settings.cwd.clone(),
            transcript: None,
            runtime_version: settings.version.clone(),
        },
        writer,
        tree,
        state,
        pump: Some(pump),
        reader,
        io,
    })
}

/// A line from Claude Code's stdout.
struct Line {
    bytes: Vec<u8>,
    span: Option<RawSpan>,
    at: Timestamp,
}

/// Archives stdout line by line and hands the lines to the pump, until stdout ends.
async fn read_stdout(stdout: ChildStdout, archive: RawArchive, lines: mpsc::Sender<Line>) {
    let mut reader = BufReader::new(stdout);
    while let Ok(Some(bytes)) = read_line(&mut reader).await {
        let at = Timestamp::now();
        let span = archive.append(Direction::Recv, &bytes).ok();
        if lines.send(Line { bytes, span, at }).await.is_err() {
            return;
        }
    }
}

#[async_trait]
impl AgentSession for ClaudeSession {
    fn session_id(&self) -> &SessionId {
        &self.session.session_id
    }

    fn session_ref(&self) -> SessionRef {
        self.session.clone()
    }

    /// Writes the prompt as one stream-json user message (the Agent SDK's
    /// `SDKUserMessage`).
    async fn send(&mut self, prompt: &str) -> Result<(), RuntimeError> {
        let message = json!({
            "type": "user",
            "message": { "role": "user", "content": [{ "type": "text", "text": prompt }] },
            "parent_tool_use_id": null
        });
        let mut stdin = self.writer.stdin.lock().await;
        {
            let mut state = lock(&self.state);
            if let Some(problem) = &state.problem {
                return Err(problem.error());
            }
            if state.turn_running {
                return Err(RuntimeError::Protocol(
                    "a turn is still running; wait for it to end".to_owned(),
                ));
            }
            state.turn_running = true;
            state.turn_ended = false;
        }
        if let Err(e) = self.writer.write(&mut stdin, &message).await {
            lock(&self.state).turn_running = false;
            return Err(e);
        }
        drop(stdin);
        self.io
            .events
            .step(
                None,
                PARSER_VERSION,
                StepPayload::Lifecycle {
                    event: lifecycle::TURN_STARTED.to_owned(),
                    text: None,
                },
            )
            .await
    }

    /// Writes another user message. Claude Code reads it after the tool call it is waiting for,
    /// or, when the turn is just over, in a turn of its own; it names the messages a turn had
    /// in `user_message_uuids`.
    async fn steer(&mut self, id: &str, text: &str) -> Result<Steered, RuntimeError> {
        let message = json!({
            "type": "user",
            "message": { "role": "user", "content": [{ "type": "text", "text": text }] },
            "parent_tool_use_id": null,
            "uuid": id
        });
        let mut stdin = self.writer.stdin.lock().await;
        {
            let mut state = lock(&self.state);
            if !state.turn_running || state.interrupted {
                return Ok(Steered::TooLate);
            }
            state.unread.push(id.to_owned());
        }
        match self.writer.write(&mut stdin, &message).await {
            Ok(()) => Ok(Steered::Written),
            Err(e) => {
                lock(&self.state).unread.retain(|unread| unread != id);
                // Part of it, or all, may be in the pipe: not `SessionEnded`, which says no.
                Err(RuntimeError::Agent(format!(
                    "the message was not written whole: {e}"
                )))
            }
        }
    }

    async fn interrupt(&mut self) -> Result<(), RuntimeError> {
        let mut stdin = self.writer.stdin.lock().await;
        let running = {
            let mut state = lock(&self.state);
            if state.turn_running {
                state.interrupted = true;
                state.interrupt_unparsed = true;
            }
            state.turn_running
        };
        if !running {
            drop(stdin);
            return self
                .io
                .events
                .notice(
                    NoticeLevel::Info,
                    "nothing_to_interrupt",
                    "no turn is running",
                )
                .await;
        }
        // The answer and the turn's end arrive on stdout; nothing is awaited here, so the
        // node's grace period runs from now.
        let request = self.writer.interrupt_request();
        let written = self.writer.write(&mut stdin, &request).await;
        drop(stdin);
        self.io
            .events
            .step(
                None,
                PARSER_VERSION,
                StepPayload::Lifecycle {
                    event: lifecycle::INTERRUPT_SENT.to_owned(),
                    text: None,
                },
            )
            .await?;
        written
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
        // Claude Code exits when its input ends, after it flushed its last telemetry. The
        // grace period runs from now, whether or not the input could be closed.
        let deadline = tokio::time::Instant::now() + grace;
        self.writer.close(grace.min(WRITE_TIMEOUT)).await;
        let tree = self.tree.lock().await.take();
        let exit = match tree {
            None => ExitInfo {
                code: None,
                signal: None,
                end: ProcessEnd::Exited,
            },
            Some(mut tree) => {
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
                                "Claude Code exited; the processes it left running were ended"
                                    .to_owned(),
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
                            "Claude Code did not exit within {} ms of its input closing",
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

impl ClaudeSession {
    /// Records that the node ended Claude Code's process tree, and why.
    async fn tree_killed_step(&self, text: String) {
        let _ = self
            .io
            .events
            .step(
                None,
                PARSER_VERSION,
                StepPayload::Lifecycle {
                    event: lifecycle::PROCESS_TREE_KILLED.to_owned(),
                    text: Some(text),
                },
            )
            .await;
    }
}

/// Reads what Claude Code writes while the session runs.
struct Pump {
    io: SessionIo,
    writer: Arc<Writer>,
    state: Arc<Mutex<State>>,
    tree: SharedTree,
    reader: Arc<Mutex<Option<JoinHandle<()>>>>,
    parser: Parser,
    /// A copy whose own session id is not known yet.
    unannounced: bool,
    settings: SessionPlan,
    stderr: Stderr,
    latest: Latest,
}

impl Pump {
    async fn run(mut self, mut incoming: mpsc::Receiver<Line>) {
        let mut poll = tokio::time::interval(ROOT_POLL);
        poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut output_deadline: Option<tokio::time::Instant> = None;
        loop {
            tokio::select! {
                line = incoming.recv() => match line {
                    Some(line) => {
                        if let Err(RuntimeError::NodeGone) = self.handle(line).await {
                            return;
                        }
                    }
                    None => break,
                },
                _ = poll.tick(), if output_deadline.is_none() => {
                    if self.root_exited().await {
                        output_deadline = Some(tokio::time::Instant::now() + OUTPUT_AFTER_EXIT);
                    }
                }
                () = sleep_until_some(output_deadline), if output_deadline.is_some() => {
                    // Claude Code is gone, but processes it started keep its output open.
                    if let Some(reader) = lock(&self.reader).take() {
                        reader.abort();
                    }
                    while let Ok(line) = incoming.try_recv() {
                        if let Err(RuntimeError::NodeGone) = self.handle(line).await {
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

    /// Whether Claude Code itself has exited (`false` once the node disposes the session).
    async fn root_exited(&self) -> bool {
        match self.tree.lock().await.as_mut() {
            Some(tree) => matches!(tree.root_try_wait(), Ok(Some(_))),
            None => false,
        }
    }

    async fn handle(&mut self, line: Line) -> Result<(), RuntimeError> {
        let trimmed = line.bytes.trim_ascii();
        if trimmed.is_empty() {
            return Ok(());
        }
        let message = match serde_json::from_slice::<Value>(trimmed) {
            Ok(message @ Value::Object(_)) => message,
            Ok(_) => {
                return self
                    .step(
                        line.span,
                        line.at,
                        None,
                        parse::unparsable_line("not a JSON object"),
                    )
                    .await;
            }
            Err(e) => {
                return self
                    .step(
                        line.span,
                        line.at,
                        None,
                        parse::unparsable_line(&e.to_string()),
                    )
                    .await;
            }
        };
        match message.get("type").and_then(Value::as_str) {
            Some("control_response") => self.control_response(&message).await,
            Some("control_request") => self.control_request(&message, &line).await,
            _ => {
                let interrupted = std::mem::take(&mut lock(&self.state).interrupt_unparsed);
                if interrupted {
                    self.parser.interrupt_sent();
                }
                self.announce(&message).await?;
                self.messages_read(&message).await?;
                for parsed in self.parser.line(&message) {
                    self.output(parsed, &line).await?;
                }
                Ok(())
            }
        }
    }

    /// Reports a copy's session once its first message names it.
    async fn announce(&mut self, message: &Value) -> Result<(), RuntimeError> {
        if !self.unannounced {
            return Ok(());
        }
        let Some(id) = message["session_id"]
            .as_str()
            .filter(|id| !id.is_empty() && *id != self.settings.session_id)
        else {
            return Ok(());
        };
        self.unannounced = false;
        let id = SessionId::new(id);
        self.parser.set_session(id.clone());
        self.io
            .events
            .emit(SessionEvent::SessionStarted {
                session_id: id,
                runtime_version: self.settings.version.clone(),
                transcript: None,
            })
            .await
    }

    /// Notes the messages Claude Code says it read, and a turn it started for one that arrived
    /// when the turn before was over.
    async fn messages_read(&mut self, message: &Value) -> Result<(), RuntimeError> {
        let (read, resumed) = {
            let mut state = lock(&self.state);
            if state.unread.is_empty() {
                return Ok(());
            }
            // A subagent's messages say nothing of the session's own turns.
            let speaks = message["type"] == "assistant" && message["parent_tool_use_id"].is_null();
            let named: Vec<&str> = message["user_message_uuids"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .collect();
            let (read, unread) = std::mem::take(&mut state.unread)
                .into_iter()
                .partition::<Vec<_>, _>(|id| named.contains(&id.as_str()));
            state.unread = unread;
            let resumed = state.turn_ended && (speaks || !read.is_empty());
            if resumed {
                state.turn_ended = false;
                state.turn_running = true;
            }
            (read, resumed)
        };
        if resumed {
            self.io.events.emit(SessionEvent::TurnResumed).await?;
        }
        for id in read {
            self.io
                .events
                .emit(SessionEvent::MessageRead { id })
                .await?;
        }
        Ok(())
    }

    async fn output(&mut self, parsed: Parsed, line: &Line) -> Result<(), RuntimeError> {
        match parsed {
            Parsed::Step {
                parent_call_id,
                payload,
            } => self.step(line.span, line.at, parent_call_id, payload).await,
            Parsed::Event(SessionEvent::TurnEnded(end)) => {
                let duplicate = {
                    let mut state = lock(&self.state);
                    let duplicate = state.turn_ended;
                    state.turn_ended = true;
                    state.turn_running = false;
                    duplicate
                };
                if duplicate {
                    Ok(())
                } else {
                    self.io.events.emit(SessionEvent::TurnEnded(end)).await
                }
            }
            Parsed::Event(SessionEvent::RateLimit(snapshot)) => {
                lock(&self.latest).insert(snapshot.limit_id.clone(), snapshot.clone());
                self.io.events.emit(SessionEvent::RateLimit(snapshot)).await
            }
            Parsed::Event(event) => self.io.events.emit(event).await,
            Parsed::Init(init) => {
                // Reported whatever the check finds: what Claude Code loaded explains a
                // refusal too.
                self.io
                    .events
                    .emit(SessionEvent::SessionInfo(
                        init.details(self.settings.billing_mode()),
                    ))
                    .await?;
                match parse::check_init(
                    &init,
                    &self.settings.permission_mode,
                    &self.settings.mcp_servers,
                ) {
                    Ok(()) => Ok(()),
                    Err(problem) => self.isolation_failed(problem, line).await,
                }
            }
        }
    }

    /// `system/init` showed the job does not run as asked: interrupt a running turn (the
    /// prompt is refused when it has not been sent yet) and end the turn as
    /// [`TurnStatus::IsolationFailed`].
    async fn isolation_failed(
        &mut self,
        problem: InitProblem,
        line: &Line,
    ) -> Result<(), RuntimeError> {
        let message = problem.message();
        let mut stdin = self.writer.stdin.lock().await;
        let (running, ended) = {
            let mut state = lock(&self.state);
            state.problem = Some(problem);
            let running = state.turn_running;
            if running {
                state.interrupted = true;
                self.parser.interrupt_sent();
            }
            let ended = state.turn_ended;
            state.turn_ended = true;
            state.turn_running = false;
            (running, ended)
        };
        if running {
            let request = self.writer.interrupt_request();
            if let Err(e) = self.writer.write(&mut stdin, &request).await {
                interrupt_failed(&self.io, &format!("the interrupt could not be sent: {e}")).await;
            }
        }
        drop(stdin);
        self.step(
            line.span,
            line.at,
            None,
            StepPayload::Error {
                message: message.clone(),
                code: Some("isolation_failed".to_owned()),
            },
        )
        .await?;
        if ended {
            return Ok(());
        }
        self.io
            .events
            .emit(SessionEvent::TurnEnded(TurnEnd {
                turn_id: None,
                status: TurnStatus::IsolationFailed,
                error: Some(message),
            }))
            .await
    }

    /// The answer to our interrupt: an error is reported; success needs nothing (the
    /// turn's result follows).
    async fn control_response(&mut self, message: &Value) -> Result<(), RuntimeError> {
        let response = &message["response"];
        if response["subtype"] == "error" {
            let error = response["error"].as_str().unwrap_or("unknown error");
            return self
                .io
                .events
                .notice(
                    NoticeLevel::Warning,
                    "interrupt_failed",
                    format!("Claude Code refused the interrupt: {error}"),
                )
                .await;
        }
        Ok(())
    }

    /// A control request from Claude Code. qarig asks for none (permissions come
    /// from the mode and the allow-list), so it is answered with an error and recorded.
    async fn control_request(&mut self, message: &Value, line: &Line) -> Result<(), RuntimeError> {
        let subtype = message["request"]["subtype"]
            .as_str()
            .unwrap_or("unknown")
            .to_owned();
        let answer = json!({
            "type": "control_response",
            "response": {
                "subtype": "error",
                "request_id": message["request_id"],
                "error": format!("qarig does not handle `{subtype}` requests")
            }
        });
        let mut stdin = self.writer.stdin.lock().await;
        let sent = self.writer.write(&mut stdin, &answer).await;
        drop(stdin);
        if let Err(e) = sent
            && !matches!(e, RuntimeError::SessionEnded)
        {
            return Err(e);
        }
        self.step(
            line.span,
            line.at,
            None,
            StepPayload::Error {
                message: format!("Claude Code sent a `{subtype}` control request; it was refused"),
                code: Some("unsupported_control_request".to_owned()),
            },
        )
        .await
    }

    async fn step(
        &self,
        source: Option<RawSpan>,
        at: Timestamp,
        parent_call_id: Option<String>,
        payload: StepPayload,
    ) -> Result<(), RuntimeError> {
        self.io
            .events
            .emit(SessionEvent::Step(StepDraft {
                node_time: at,
                source,
                parser_version: PARSER_VERSION.to_owned(),
                turn_id: None,
                parent_call_id,
                payload,
            }))
            .await
    }

    /// Claude Code's output ended while the node was not disposing the session: it exited
    /// on its own (a crash, a configuration error, or a turn that ended without a result).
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
        let during_turn = lock(&self.state).turn_running;
        let mut text = match exit.code {
            Some(code) => format!("Claude Code exited with code {code}"),
            None => "Claude Code closed its output".to_owned(),
        };
        if during_turn {
            text.push_str(" during a turn, without a result");
        }
        let stderr = self.stderr.last_lines().await;
        if !stderr.is_empty() {
            text.push_str(": ");
            text.push_str(&self.io.redactor.redact_str(&stderr));
        }
        self.step(
            None,
            Timestamp::now(),
            None,
            StepPayload::Lifecycle {
                event: lifecycle::PROCESS_EXITED.to_owned(),
                text: Some(text),
            },
        )
        .await?;
        self.io.events.emit(SessionEvent::Exited { exit }).await
    }
}

/// Reports that an interrupt could not be sent; errors sending the notice are ignored
/// (the node may be gone).
async fn interrupt_failed(io: &SessionIo, message: &str) {
    let _ = io
        .events
        .notice(NoticeLevel::Warning, "interrupt_failed", message)
        .await;
}

/// The error of a spawn that failed: when the standard library refused to pass the
/// arguments to a batch file (an npm installation's `claude.cmd`), because `cmd.exe` could
/// not take them safely, an explanation and what to install instead; the attempt ends as
/// `infra_error`.
fn explain_spawn(program: &std::path::Path, error: PlatformError) -> RuntimeError {
    if let PlatformError::Spawn { source, .. } = &error
        && source.kind() == std::io::ErrorKind::InvalidInput
        && super::discover::is_batch_file(program)
    {
        return RuntimeError::Unavailable {
            runtime: RuntimeId::ClaudeCode,
            detail: format!(
                "Windows refused to start the batch file {} with this job's arguments ({source}): \
                 an npm installation's `claude.cmd` runs through cmd.exe, which cannot take \
                 every argument safely; install Claude Code's native build (`claude.exe`) or \
                 set `[runtimes.claude-code] executable` to one",
                program.display()
            ),
        };
    }
    RuntimeError::Platform(error)
}

/// Sleeps until `deadline`, or forever without one.
async fn sleep_until_some(deadline: Option<tokio::time::Instant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(deadline).await,
        None => std::future::pending().await,
    }
}
