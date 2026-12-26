//! A command instead of an agent (`qarig run`, ADR 0033): the node starts a program with its
//! arguments and reports what it printed and how it ended. No model is involved, so it costs no
//! quota.
//!
//! It is a [`Runtime`] like the agents', so everything around a job is the same: the queue,
//! devices, worktrees, stopping, the raw archive, at most one execution. The "prompt" is the
//! command line as a JSON array of strings. No shell reads it: a pipe or a variable needs a shell
//! named by the caller.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use qarig_platform::{AttemptMarker, ProcessTree};
use qarig_protocol::domain::RuntimeId;
use qarig_protocol::ids::SessionId;
use qarig_protocol::node::{ExitInfo, ProcessEnd, ProcessIdentity};
use qarig_protocol::steps::{StepPayload, ToolKind, ToolStatus};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, AsyncRead, BufReader};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use crate::RuntimeError;
use crate::approval::{AgentRequest, Decision};
use crate::archive::Direction;
use crate::info::{QuotaSnapshot, RuntimeInfo};
use crate::io::{
    SessionEvent, SessionExit, SessionIo, TurnEnd, TurnStatus, VerdictOutcome, exit_info,
};
use crate::job::{JobDir, JobSpec};
use crate::plan::{EnvValue, LaunchPlan};
use crate::runtime::{AgentSession, Artifact, Runtime, SessionRef};

/// How much of the end of the output goes with the result. The whole output is in the raw
/// archive.
const TAIL_BYTES: usize = 32 * 1024;

/// The longest part of one line that is kept.
const LINE_BYTES: usize = 8 * 1024;

/// How often the latest output is shown while the command runs.
const SHOW_INTERVAL: Duration = Duration::from_secs(10);

/// How much of it is shown.
const SHOW_BYTES: usize = 2 * 1024;

/// How long the output may stay open after the program ended: something it started may still
/// hold it.
const OUTPUT_GRACE: Duration = Duration::from_secs(2);

/// How long ending the process tree may take.
const KILL_TIMEOUT: Duration = Duration::from_secs(10);

/// The step parser's name.
const PARSER: &str = "command/1";

/// Runs commands ([`RuntimeId::Command`]).
#[derive(Debug, Clone, Default)]
pub struct CommandRuntime;

/// What `start` needs besides the command line.
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SessionPlan {
    job: qarig_protocol::ids::JobId,
    attempt: qarig_protocol::ids::AttemptNo,
    lease_epoch: qarig_protocol::ids::LeaseEpoch,
    job_dir: PathBuf,
    /// The command line as it was given.
    command: Vec<String>,
}

/// The command line in a job's prompt.
pub fn command_line(prompt: &str) -> Result<Vec<String>, String> {
    let command: Vec<String> = serde_json::from_str(prompt)
        .map_err(|e| format!("the command is not a JSON array of strings: {e}"))?;
    if command.first().is_none_or(|program| program.is_empty()) {
        return Err("the command is empty".to_owned());
    }
    if command.iter().any(|part| part.contains('\0')) {
        return Err("the command contains a NUL character".to_owned());
    }
    Ok(command)
}

/// The program `name` stands for: a path as it is, relative ones in `cwd`; a plain name is
/// looked for on `PATH`, on Windows also with the endings of `PATHEXT` (`pnpm` is `pnpm.cmd`),
/// which starting a process does not do by itself.
fn find_program(name: &str, cwd: &Path) -> Option<PathBuf> {
    let given = Path::new(name);
    let endings: Vec<String> = if cfg!(windows) {
        let list = std::env::var("PATHEXT").unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".to_owned());
        let list = list.split(';').filter(|e| !e.is_empty()).map(str::to_owned);
        match given.extension() {
            Some(_) => std::iter::once(String::new()).chain(list).collect(),
            None => list.collect(),
        }
    } else {
        vec![String::new()]
    };
    let with_endings = |base: PathBuf| {
        endings.iter().find_map(|ending| {
            let mut path = base.clone().into_os_string();
            path.push(ending);
            let path = PathBuf::from(path);
            path.is_file().then_some(path)
        })
    };
    if given.components().count() > 1 || given.is_absolute() {
        return with_endings(cwd.join(given));
    }
    std::env::split_paths(&std::env::var_os("PATH")?)
        .filter(|dir| dir.is_absolute())
        .find_map(|dir| with_endings(dir.join(given)))
}

#[async_trait]
impl Runtime for CommandRuntime {
    fn id(&self) -> RuntimeId {
        RuntimeId::Command
    }

    async fn detect(&self) -> RuntimeInfo {
        RuntimeInfo {
            installed: true,
            ..RuntimeInfo::not_installed(self.id())
        }
    }

    async fn quota(&self) -> Option<QuotaSnapshot> {
        None
    }

    async fn prepare(&self, job: &JobSpec, dir: &JobDir) -> Result<LaunchPlan, RuntimeError> {
        let command = command_line(&job.prompt).map_err(RuntimeError::InvalidPlan)?;
        let cwd = qarig_platform::paths::plain(&job.working_dir);
        let program = find_program(&command[0], &cwd).ok_or_else(|| {
            RuntimeError::InvalidPlan(format!("there is no program `{}` here", command[0]))
        })?;
        let session = SessionPlan {
            job: job.job,
            attempt: job.attempt,
            lease_epoch: job.lease_epoch,
            job_dir: dir.path().to_path_buf(),
            command: command.clone(),
        };
        Ok(LaunchPlan {
            runtime: self.id(),
            program,
            args: command[1..].to_vec(),
            env: job.base_env().into_iter().collect(),
            mcp_env: Default::default(),
            env_remove: Vec::new(),
            cwd,
            files: Vec::new(),
            copies: Vec::new(),
            session: serde_json::to_value(session)
                .map_err(|e| RuntimeError::InvalidPlan(e.to_string()))?,
        })
    }

    async fn start(
        &self,
        plan: LaunchPlan,
        io: SessionIo,
    ) -> Result<Box<dyn AgentSession>, RuntimeError> {
        let session: SessionPlan = serde_json::from_value(plan.session.clone())
            .map_err(|e| RuntimeError::InvalidPlan(format!("not a command's plan: {e}")))?;
        let marker = plan
            .env
            .get(qarig_platform::ATTEMPT_MARKER_ENV_VAR)
            .and_then(|value| match value {
                EnvValue::Literal(value) => Some(AttemptMarker::from_value(value.clone())),
                _ => None,
            });
        let mut command = plan.command()?;
        command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut tree = ProcessTree::spawn(command)?;
        if let Some(marker) = marker {
            tree = tree.with_marker(marker);
        }
        let identity = tree.identity();
        io.events
            .emit(SessionEvent::Spawned {
                process: ProcessIdentity {
                    pid: identity.pid,
                    start_time: identity.start_time,
                },
            })
            .await?;
        // One execution, one id: there is nothing to go on from.
        let session_id = SessionId::new(format!(
            "command-{}-{}",
            session.job.get(),
            session.lease_epoch.get()
        ));
        io.events
            .emit(SessionEvent::SessionStarted {
                session_id: session_id.clone(),
                runtime_version: None,
                transcript: None,
            })
            .await?;
        let reference = SessionRef {
            runtime: plan.runtime.clone(),
            job: session.job,
            attempt: session.attempt,
            lease_epoch: session.lease_epoch,
            session_id,
            job_dir: session.job_dir,
            working_dir: plan.cwd.clone(),
            transcript: None,
            runtime_version: None,
        };
        let (stop, stopped) = mpsc::unbounded_channel();
        let exit = Arc::new(Mutex::new(None));
        let running = tokio::spawn(run(tree, session.command, io, stopped, Arc::clone(&exit)));
        Ok(Box::new(CommandSession {
            reference,
            stop,
            exit,
            running: Some(running),
        }))
    }

    async fn collect(&self, _session: &SessionRef) -> Result<Vec<Artifact>, RuntimeError> {
        Ok(Vec::new())
    }
}

/// The end of the output.
#[derive(Default)]
struct Tail {
    lines: VecDeque<String>,
    bytes: usize,
    cut: bool,
}

impl Tail {
    fn push(&mut self, line: String) {
        self.bytes += line.len() + 1;
        self.lines.push_back(line);
        while self.bytes > TAIL_BYTES && self.lines.len() > 1 {
            if let Some(gone) = self.lines.pop_front() {
                self.bytes -= gone.len() + 1;
                self.cut = true;
            }
        }
    }

    /// The last lines that fit into `max` bytes, whole.
    fn text(&self, max: usize) -> String {
        let mut size = 0;
        let kept = self
            .lines
            .iter()
            .rev()
            .take_while(|line| {
                size += line.len() + 1;
                size <= max
            })
            .count()
            .max(1);
        let skipped = self.lines.len().saturating_sub(kept);
        let lines: Vec<&str> = self
            .lines
            .iter()
            .skip(skipped)
            .map(String::as_str)
            .collect();
        lines.join("\n")
    }
}

/// Archives a stream line by line and hands the lines on as text, without colours.
async fn read<R: AsyncRead + Unpin>(
    stream: Option<R>,
    direction: Direction,
    io: Arc<SessionIo>,
    lines: mpsc::Sender<String>,
) {
    let Some(stream) = stream else { return };
    let mut reader = BufReader::new(stream);
    loop {
        let mut line = Vec::new();
        match reader.read_until(b'\n', &mut line).await {
            Ok(0) | Err(_) => return,
            Ok(_) => {}
        }
        while matches!(line.last(), Some(b'\n' | b'\r')) {
            line.pop();
        }
        let _ = io.archive.append(direction, &line);
        // A progress bar rewrites its line: only what it left there counts.
        let shown = line.rsplit(|b| *b == b'\r').next().unwrap_or(&line);
        let shown = &shown[..shown.len().min(LINE_BYTES)];
        let text = io.redactor.redact(shown).into_owned();
        if lines
            .send(without_escapes(&qarig_platform::console_text(&text)))
            .await
            .is_err()
        {
            return;
        }
    }
}

/// `text` without terminal control sequences.
fn without_escapes(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' {
            if chars.next() == Some('[') {
                chars.by_ref().find(|c| ('@'..='~').contains(c));
            }
        } else if c == '\t' || !c.is_control() {
            out.push(c);
        }
    }
    out
}

/// Waits for the command, showing its output meanwhile, and reports how it ended.
async fn run(
    mut tree: ProcessTree,
    command: Vec<String>,
    io: SessionIo,
    mut stopped: mpsc::UnboundedReceiver<()>,
    exit: Arc<Mutex<Option<ExitInfo>>>,
) -> Result<(), RuntimeError> {
    let started = std::time::Instant::now();
    let io = Arc::new(io);
    let title = command.join(" ");
    let _ = io
        .events
        .step(
            None,
            PARSER,
            StepPayload::ToolCall {
                call_id: "command".to_owned(),
                tool_kind: ToolKind::Command,
                title: title.clone(),
                input: serde_json::json!({ "command": command }),
                status: ToolStatus::InProgress,
                mcp_server: None,
            },
        )
        .await;
    let (sender, mut lines) = mpsc::channel(256);
    let readers = [
        tokio::spawn(read(
            tree.take_stdout(),
            Direction::Recv,
            Arc::clone(&io),
            sender.clone(),
        )),
        tokio::spawn(read(
            tree.take_stderr(),
            Direction::Stderr,
            Arc::clone(&io),
            sender,
        )),
    ];
    let mut tail = Tail::default();
    let mut fresh = false;
    let mut open = true;
    let mut was_stopped = false;
    let mut show = tokio::time::interval(SHOW_INTERVAL);
    show.reset();
    let mut look = tokio::time::interval(Duration::from_millis(50));
    look.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut drain_until: Option<tokio::time::Instant> = None;
    let mut status = None;
    loop {
        tokio::select! {
            line = lines.recv(), if open => match line {
                Some(line) => { tail.push(line); fresh = true; }
                None => open = false,
            },
            _ = show.tick() => if fresh {
                fresh = false;
                let _ = io.events.step(None, PARSER, StepPayload::Message { markdown: tail.text(SHOW_BYTES) }).await;
            },
            Some(()) = stopped.recv(), if !was_stopped => {
                was_stopped = true;
                let _ = tree.start_kill();
            }
            _ = look.tick() => {
                if status.is_none() {
                    status = tree.root_try_wait()?;
                    if status.is_some() {
                        drain_until = Some(tokio::time::Instant::now() + OUTPUT_GRACE);
                    }
                }
            }
        }
        if status.is_some()
            && (!open || drain_until.is_some_and(|until| tokio::time::Instant::now() >= until))
        {
            break;
        }
    }
    // What it left running holds the output; nothing of a job outlives it.
    let _ = tree.kill_tree(KILL_TIMEOUT).await;
    for reader in readers {
        reader.abort();
    }
    while let Ok(line) = lines.try_recv() {
        tail.push(line);
    }
    let end = if was_stopped {
        ProcessEnd::Killed
    } else {
        ProcessEnd::Exited
    };
    let info = status.map_or(
        ExitInfo {
            code: None,
            signal: None,
            end,
        },
        |status| exit_info(status, end),
    );
    *exit.lock().unwrap_or_else(PoisonError::into_inner) = Some(info.clone());
    let code = info.code;
    let good = code == Some(0) && !was_stopped;
    let output = tail.text(TAIL_BYTES);
    let _ = io
        .events
        .step(
            None,
            PARSER,
            StepPayload::ToolResult {
                call_id: "command".to_owned(),
                status: if good {
                    ToolStatus::Completed
                } else {
                    ToolStatus::Failed
                },
                output: output.clone(),
                exit_code: code.and_then(|code| i32::try_from(code).ok()),
                duration_ms: u64::try_from(started.elapsed().as_millis()).ok(),
            },
        )
        .await;
    let ended = match (&code, &info.signal) {
        (Some(code), _) => format!("exit code {code}"),
        (None, Some(signal)) => format!("ended by {signal}"),
        (None, None) => "no exit code".to_owned(),
    };
    let note = if tail.cut {
        " (the end of the output)"
    } else {
        ""
    };
    let _ = io
        .events
        .step(
            None,
            PARSER,
            StepPayload::Message {
                markdown: format!("{ended}{note}\n\n{output}"),
            },
        )
        .await;
    if !was_stopped {
        let verdict = serde_json::json!({
            "verdict": if good { "passed" } else { "failed" },
            "summary": ended,
        });
        let _ = io
            .events
            .emit(SessionEvent::Verdict(VerdictOutcome::parse(Some(
                &verdict.to_string(),
            ))))
            .await;
    }
    io.events
        .emit(SessionEvent::TurnEnded(TurnEnd {
            turn_id: None,
            status: if was_stopped {
                TurnStatus::Interrupted
            } else {
                TurnStatus::Completed
            },
            error: None,
        }))
        .await
}

/// A command that runs or ran.
struct CommandSession {
    reference: SessionRef,
    stop: mpsc::UnboundedSender<()>,
    exit: Arc<Mutex<Option<ExitInfo>>>,
    running: Option<JoinHandle<Result<(), RuntimeError>>>,
}

#[async_trait]
impl AgentSession for CommandSession {
    fn session_id(&self) -> &SessionId {
        &self.reference.session_id
    }

    fn session_ref(&self) -> SessionRef {
        self.reference.clone()
    }

    /// It runs since it was started.
    async fn send(&mut self, _prompt: &str) -> Result<(), RuntimeError> {
        Ok(())
    }

    async fn interrupt(&mut self) -> Result<(), RuntimeError> {
        let _ = self.stop.send(());
        Ok(())
    }

    async fn on_request(&mut self, _request: AgentRequest) -> Result<Decision, RuntimeError> {
        Err(RuntimeError::NotImplemented("a command asks nothing"))
    }

    async fn dispose(mut self: Box<Self>, _grace: Duration) -> Result<SessionExit, RuntimeError> {
        let _ = self.stop.send(());
        if let Some(mut running) = self.running.take()
            && tokio::time::timeout(KILL_TIMEOUT + OUTPUT_GRACE, &mut running)
                .await
                .is_err()
        {
            // Dropping the tree ends it as well.
            running.abort();
            let _ = running.await;
        }
        let exit = self
            .exit
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        exit.map(|exit| SessionExit { exit })
            .ok_or(RuntimeError::SessionEnded)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_command_line_is_a_list_of_strings() {
        assert_eq!(
            command_line(r#"["git","log","-1 | sort"]"#).ok(),
            Some(vec!["git".into(), "log".into(), "-1 | sort".into()])
        );
        for bad in ["git log", "[]", r#"[""]"#, "[1]", "[\"a\\u0000b\"]"] {
            assert!(command_line(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn the_tail_keeps_whole_lines_and_says_that_it_was_cut() {
        let mut tail = Tail::default();
        for n in 0..10_000 {
            tail.push(format!("line {n}"));
        }
        assert!(tail.cut && tail.bytes <= TAIL_BYTES);
        assert!(tail.text(TAIL_BYTES).ends_with("line 9998\nline 9999"));
        assert_eq!(tail.text(20), "line 9998\nline 9999");
        assert_eq!(Tail::default().text(20), "");
    }

    #[test]
    fn colours_and_control_characters_are_left_out() {
        assert_eq!(
            without_escapes("\u{1b}[32mok\u{1b}[0m\u{7}\tdone"),
            "ok\tdone"
        );
        assert_eq!(without_escapes("\u{1b}"), "");
    }

    #[test]
    fn programs_are_found_as_a_shell_would() {
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let name = if cfg!(windows) { "tool.cmd" } else { "tool" };
        std::fs::write(dir.path().join(name), "").unwrap_or_else(|e| panic!("{e}"));
        assert!(find_program("./tool", dir.path()).is_some());
        assert!(find_program("git", dir.path()).is_some());
        assert_eq!(find_program("no-such-program-anywhere", dir.path()), None);
        // Not from the working directory, whose content is what is tested.
        assert_eq!(find_program("tool", dir.path()), None);
    }
}
