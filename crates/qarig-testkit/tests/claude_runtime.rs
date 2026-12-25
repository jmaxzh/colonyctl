//! The Claude Code runtime driven like the node drives it (detect, prepare, write the plan,
//! resolve secrets, start, send, consume events, interrupt, dispose, collect), against
//! `fake-claude` processes. No real `claude` CLI (ADR 0018), no network, no login.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use qarig_platform::{AttemptMarker, ProcessIdentity};
use qarig_protocol::domain::{
    AgentDefSnapshot, Effort, Permissions, ResolvedAgentDef, RuntimeId, SkillRef,
    SnapshotMcpServer, SnapshotRequirements, Verdict, VerdictMode,
};
use qarig_protocol::ids::{AgentName, AttemptNo, JobId, LeaseEpoch, TaskId};
use qarig_protocol::node::{ActiveMcpServer, ArtifactKind, ProcessEnd};
use qarig_protocol::steps::{FileChangeKind, StepPayload, ToolKind, lifecycle};
use qarig_protocol::usage::{RateLimitStatus, TokenCounts};
use qarig_runtimes::archive::read_archive;
use qarig_runtimes::io::VerdictOutcome;
use qarig_runtimes::{
    AgentSession, ApprovalPolicy, BillingMode, ClaudeCodeRuntime, ClaudeOptions, EventSink, JobDir,
    JobSpec, LaunchPlan, LoginState, RawArchive, RawHeader, Redactor, Runtime, RuntimeError,
    SessionDetails, SessionEvent, TelemetryEndpoint, TurnEnd, TurnStatus,
};
use qarig_testkit::{
    FAKE_CLAUDE_LOG_FILE_NAME, FAKE_CLAUDE_SCENARIO_FILE_NAME, FAKE_CLAUDE_VERSION, TestResult,
    eventually, fake_claude, fake_claude_options, grandchild_process,
};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::sync::mpsc::Receiver;

const SECRET: &str = "tok-secret-4711";
const WAIT: Duration = Duration::from_secs(30);

/// One attempt in a temporary directory: `claude/` (`CLAUDE_CONFIG_DIR`), `work/`, `data/`.
struct Attempt {
    dir: TempDir,
    runtime: ClaudeCodeRuntime,
    spec: JobSpec,
    job_dir: JobDir,
}

fn definition() -> ResolvedAgentDef {
    ResolvedAgentDef {
        runtime: RuntimeId::ClaudeCode,
        model: Some("claude-fable-5-2".into()),
        effort: Some(Effort::new("high")),
        instructions: Some("Test the thing.".into()),
        skills: vec![],
        mcp: BTreeMap::from([(
            "mobile".to_owned(),
            SnapshotMcpServer {
                command: Some("mobile-mcp".into()),
                env: BTreeMap::from([("MOBILE_TOKEN".into(), "${node:MOBILE_TOKEN}".into())]),
                ..SnapshotMcpServer::default()
            },
        )]),
        permissions: Permissions::WorkspaceWrite,
        requires: SnapshotRequirements::default(),
        verdict: VerdictMode::Structured,
        user_plugins: false,
    }
}

/// A node instance id of the test's own: attempt markers must be unique on the machine
/// (on Unix ending an attempt also ends every process carrying its marker).
fn test_instance(dir: &TempDir) -> String {
    let name = dir.path().file_name().unwrap_or_default().to_string_lossy();
    format!("test-node-{name}")
}

impl Attempt {
    fn new(scenario: &str, definition: ResolvedAgentDef) -> TestResult<Self> {
        Self::with_settings(json!({ "scenario": scenario }), definition)
    }

    /// An attempt whose `fake-claude.json` is `settings`.
    fn with_settings(settings: Value, definition: ResolvedAgentDef) -> TestResult<Self> {
        let dir = tempfile::Builder::new().prefix("cl").tempdir()?;
        let claude = dir.path().join("claude");
        let work = dir.path().join("work");
        std::fs::create_dir_all(&claude)?;
        std::fs::create_dir_all(&work)?;
        // Resolved, as the node passes it: macOS's temporary directory is a symbolic link.
        let work = qarig_platform::paths::plain(&std::fs::canonicalize(&work)?);
        std::fs::write(
            claude.join(FAKE_CLAUDE_SCENARIO_FILE_NAME),
            settings.to_string(),
        )?;
        let runtime = ClaudeCodeRuntime::new(fake_claude_options(&fake_claude!(), &claude));
        let lease_epoch = LeaseEpoch::new(3);
        let spec = JobSpec {
            job: JobId::new(7),
            task: TaskId::new("cli:1"),
            attempt: AttemptNo::FIRST,
            lease_epoch,
            agent: AgentDefSnapshot::new(AgentName::new("claude-tester"), false, definition)?,
            prompt: "Check the build.".into(),
            working_dir: work,
            telemetry: None,
            timeout: None,
            marker: AttemptMarker::new(&test_instance(&dir), lease_epoch.get()),
            fork: None,
        };
        let job_dir = JobDir::for_attempt(
            &dir.path().join("data"),
            spec.job,
            spec.attempt,
            spec.lease_epoch,
        );
        job_dir.create()?;
        Ok(Self {
            dir,
            runtime,
            spec,
            job_dir,
        })
    }

    fn config_dir(&self) -> PathBuf {
        self.dir.path().join("claude")
    }

    /// Prepares and starts the attempt as the node does.
    async fn start(
        &self,
    ) -> Result<(Box<dyn AgentSession>, Receiver<SessionEvent>, LaunchPlan), RuntimeError> {
        let plan = self.runtime.prepare(&self.spec, &self.job_dir).await?;
        let (session, receiver) = self.start_plan(&plan).await?;
        Ok((session, receiver, plan))
    }

    /// Starts the attempt from `plan` as the node does: writes it, resolves its secrets.
    async fn start_plan(
        &self,
        plan: &LaunchPlan,
    ) -> Result<(Box<dyn AgentSession>, Receiver<SessionEvent>), RuntimeError> {
        self.job_dir.write_plan(plan)?;
        let redactor = Redactor::default();
        let secrets = |name: &str| (name == "MOBILE_TOKEN").then(|| SECRET.to_owned());
        let resolved = plan.resolve_secrets(&secrets, &redactor)?;
        let archive = RawArchive::create(
            &self.job_dir.raw_archive(),
            &RawHeader::new(
                self.spec.job,
                self.spec.attempt,
                self.spec.lease_epoch,
                RuntimeId::ClaudeCode,
            ),
            redactor.clone(),
        )?;
        let (events, receiver) = EventSink::channel(1024);
        let io = qarig_runtimes::SessionIo {
            events,
            archive,
            approvals: ApprovalPolicy::for_job(&self.spec),
            redactor,
        };
        let session = self.runtime.start(resolved, io).await?;
        Ok((session, receiver))
    }

    /// Everything fake-claude logged, one JSON value per line.
    fn log_entries(&self) -> Vec<Value> {
        std::fs::read_to_string(self.config_dir().join(FAKE_CLAUDE_LOG_FILE_NAME))
            .unwrap_or_default()
            .lines()
            .filter_map(|line| serde_json::from_str(line).ok())
            .collect()
    }

    /// The job's start entry (the last one with a command line that is not `auth
    /// status`), then every line it received.
    fn log(&self) -> TestResult<(Value, Vec<Value>)> {
        let lines = self.log_entries();
        let at = lines
            .iter()
            .rposition(|l| l["argv"].is_array() && l["argv"][0] != "auth")
            .ok_or("fake-claude logged no job")?;
        Ok((
            lines[at].clone(),
            lines[at + 1..]
                .iter()
                .filter(|l| !l["recv"].is_null())
                .map(|l| l["recv"].clone())
                .collect(),
        ))
    }
}

/// Receives events until `stop` matches one (included), at most [`WAIT`].
async fn events_until(
    receiver: &mut Receiver<SessionEvent>,
    stop: impl Fn(&SessionEvent) -> bool,
) -> TestResult<Vec<SessionEvent>> {
    let mut seen = Vec::new();
    let deadline = tokio::time::Instant::now() + WAIT;
    loop {
        let event = tokio::time::timeout_at(deadline, receiver.recv())
            .await
            .map_err(|_| format!("no matching event within {WAIT:?}; saw {seen:#?}"))?
            .ok_or("the event channel closed")?;
        let done = stop(&event);
        seen.push(event);
        if done {
            return Ok(seen);
        }
    }
}

fn turn_ended(event: &SessionEvent) -> bool {
    matches!(event, SessionEvent::TurnEnded(_))
}

fn tool_call(event: &SessionEvent) -> bool {
    matches!(event, SessionEvent::Step(step) if matches!(step.payload, StepPayload::ToolCall { .. }))
}

fn steps(events: &[SessionEvent]) -> Vec<&StepPayload> {
    events
        .iter()
        .filter_map(|e| match e {
            SessionEvent::Step(step) => Some(&step.payload),
            _ => None,
        })
        .collect()
}

fn lifecycle_texts<'a>(events: &'a [SessionEvent], name: &str) -> Vec<&'a str> {
    steps(events)
        .into_iter()
        .filter_map(|p| match p {
            StepPayload::Lifecycle { event, text } if event == name => {
                Some(text.as_deref().unwrap_or(""))
            }
            _ => None,
        })
        .collect()
}

fn last_turn(events: &[SessionEvent]) -> Option<&TurnEnd> {
    events.iter().rev().find_map(|e| match e {
        SessionEvent::TurnEnded(end) => Some(end),
        _ => None,
    })
}

async fn drain(receiver: &mut Receiver<SessionEvent>) -> Vec<SessionEvent> {
    let mut rest = Vec::new();
    while let Ok(event) = receiver.try_recv() {
        rest.push(event);
    }
    rest
}

/// Whether the test's environment holds an API key, which makes Claude Code bill it.
fn api_key_in_env() -> bool {
    ["ANTHROPIC_API_KEY", "ANTHROPIC_AUTH_TOKEN"]
        .iter()
        .any(|name| std::env::var_os(name).is_some_and(|v| !v.is_empty()))
}

/// The messages of `kind` (`type`) fake-claude received.
fn received<'a>(lines: &'a [Value], kind: &str) -> Vec<&'a Value> {
    lines.iter().filter(|m| m["type"] == kind).collect()
}

#[tokio::test]
async fn detect_reports_the_version_the_login_and_the_billing() -> TestResult {
    let attempt = Attempt::new("success", definition())?;
    let info = attempt.runtime.detect().await;
    assert!(info.installed, "{info:?}");
    assert_eq!(info.version.as_deref(), Some(FAKE_CLAUDE_VERSION));
    assert_eq!(info.login, LoginState::LoggedIn);
    assert_eq!(info.executable, Some(fake_claude!()));
    if api_key_in_env() {
        assert_eq!(info.billing, BillingMode::Api);
        assert!(info.warnings.iter().any(|w| w.contains("API key")));
    } else {
        assert_eq!(info.billing, BillingMode::Subscription);
        assert!(info.warnings.is_empty(), "{:?}", info.warnings);
    }
    // `auth status` is asked once a minute at most.
    attempt.runtime.detect().await;
    let asked = attempt
        .log_entries()
        .iter()
        .filter(|l| l["argv"] == json!(["auth", "status"]))
        .count();
    assert_eq!(asked, 1);
    // No session has reported a rate limit yet.
    assert!(attempt.runtime.quota().await.is_none());

    let logged_out = Attempt::new("not-logged-in", definition())?;
    assert_eq!(
        logged_out.runtime.detect().await.login,
        LoginState::LoggedOut
    );
    let api_key = Attempt::new("api-key", definition())?;
    let info = api_key.runtime.detect().await;
    assert_eq!(info.login, LoginState::LoggedIn);
    assert_eq!(info.billing, BillingMode::Api);
    Ok(())
}

#[tokio::test]
async fn a_successful_turn_end_to_end() -> TestResult {
    let attempt = Attempt::new("success", definition())?;
    let (mut session, mut events, plan) = attempt.start().await?;
    let session_id = plan.session["sessionId"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    assert_eq!(session.session_id().as_str(), session_id);
    session.send(&attempt.spec.prompt).await?;
    let seen = events_until(&mut events, turn_ended).await?;

    assert!(matches!(seen[0], SessionEvent::Spawned { .. }));
    let SessionEvent::SessionStarted {
        session_id: started,
        runtime_version,
        ..
    } = &seen[1]
    else {
        panic!("expected SessionStarted, got {:?}", seen[1]);
    };
    assert_eq!(started.as_str(), session_id);
    assert_eq!(runtime_version.as_deref(), Some(FAKE_CLAUDE_VERSION));

    // The session reports itself at once (version, billing) and again with `system/init`.
    let infos: Vec<&SessionDetails> = seen
        .iter()
        .filter_map(|e| match e {
            SessionEvent::SessionInfo(details) => Some(details),
            _ => None,
        })
        .collect();
    assert_eq!(infos.len(), 2, "{infos:?}");
    assert!(matches!(seen[2], SessionEvent::SessionInfo(_)));
    let billing = if api_key_in_env() {
        BillingMode::Api
    } else {
        BillingMode::Subscription
    };
    assert_eq!(infos[0].cli_version.as_deref(), Some(FAKE_CLAUDE_VERSION));
    assert_eq!(infos[0].billing, Some(billing));
    assert_eq!(infos[0].report, None);
    let init = infos[1];
    assert_eq!(init.cli_version.as_deref(), Some(FAKE_CLAUDE_VERSION));
    assert_eq!(init.model.as_deref(), Some("claude-fable-5-2"));
    assert_eq!(init.billing, Some(billing));
    assert_eq!(
        init.active_mcp,
        Some(vec![ActiveMcpServer {
            name: "mobile".into(),
            status: "connected".into()
        }])
    );
    let report = Value::Object(init.report.clone().ok_or("no report")?);
    assert_eq!(report["permissionMode"], "acceptEdits");
    assert_eq!(report["outputStyle"], "default");
    assert_eq!(report["apiKeySource"], "none");
    assert_eq!(
        report["mcpServers"],
        json!([{"name": "mobile", "status": "connected"}])
    );
    let tools = report["tools"].as_array().ok_or("no tools")?;
    assert!(tools.contains(&json!("Edit")) && !tools.contains(&json!("WebFetch")));
    assert_eq!(report["plugins"], json!([]));
    // Names only: no path of the test machine.
    assert!(
        !report
            .to_string()
            .contains(&*attempt.dir.path().to_string_lossy()),
        "{report}"
    );

    let payloads = steps(&seen);
    let started_steps = lifecycle_texts(&seen, lifecycle::SESSION_STARTED);
    assert!(
        started_steps[0].contains("permission mode acceptEdits")
            && started_steps[0].contains("mobile"),
        "{started_steps:?}"
    );
    assert!(
        payloads
            .iter()
            .any(|p| matches!(p, StepPayload::Thinking { text } if text == "Looking at the task."))
    );
    assert!(
        payloads
            .iter()
            .any(|p| matches!(p, StepPayload::Message { markdown } if markdown == "all good"))
    );
    let totals = seen
        .iter()
        .find_map(|e| match e {
            SessionEvent::UsageTotals(totals) => Some(totals.tokens),
            _ => None,
        })
        .ok_or("no usage totals")?;
    assert_eq!(
        totals,
        TokenCounts {
            input_uncached: 1500,
            cache_read: 11_000,
            cache_write: 800,
            output: 420,
            reasoning: None,
        }
    );
    assert!(seen.iter().any(|e| matches!(
        e,
        SessionEvent::Verdict(VerdictOutcome::Reported(report))
            if report.verdict == Verdict::Passed && report.summary == "all good"
    )));
    assert_eq!(
        last_turn(&seen).map(|t| t.status),
        Some(TurnStatus::Completed)
    );

    // Every step from Claude Code points at its line in the raw archive.
    let archive = read_archive(&attempt.job_dir.raw_archive())?;
    for event in &seen {
        if let SessionEvent::Step(step) = event
            && let Some(span) = step.source
        {
            assert!(archive.iter().any(|entry| entry.span == span), "{step:?}");
        }
    }

    // What qarig passed: the plan's command line, no prompt and no secret on it; the
    // prompt as a stream-json user message; the secret in the environment only.
    let (start, received_lines) = attempt.log()?;
    let argv: Vec<&str> = start["argv"]
        .as_array()
        .ok_or("no argv")?
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert_eq!(
        argv,
        plan.args.iter().map(String::as_str).collect::<Vec<_>>()
    );
    assert!(
        !argv
            .iter()
            .any(|a| a.contains(SECRET) || a.contains("Check the build"))
    );
    let users = received(&received_lines, "user");
    assert_eq!(users.len(), 1);
    assert_eq!(
        *users[0],
        json!({
            "type": "user",
            "message": { "role": "user", "content": [{ "type": "text", "text": "Check the build." }] },
            "parent_tool_use_id": null
        })
    );
    assert_eq!(start["mcpEnvResolved"]["mobile"], true);
    let names = start["envNames"].as_array().ok_or("no names")?;
    assert!(names.iter().any(|n| n == "QARIG_MCP_MOBILE_MOBILE_TOKEN"));
    assert_eq!(start["env"]["DISABLE_AUTOUPDATER"], "1");
    assert_eq!(start["env"]["DISABLE_ERROR_REPORTING"], "1");
    assert_eq!(start["env"]["QARIG_JOB_ID"], "7");
    assert_eq!(
        start["env"]["CLAUDE_CONFIG_DIR"],
        json!(attempt.config_dir().to_string_lossy())
    );
    assert!(start["env"]["OTEL_EXPORTER_OTLP_ENDPOINT"].is_null());
    let mcp = std::fs::read_to_string(attempt.job_dir.path().join("config").join("mcp.json"))?;
    assert!(
        mcp.contains("${QARIG_MCP_MOBILE_MOBILE_TOKEN}") && !mcp.contains(SECRET),
        "{mcp}"
    );

    let artifacts = attempt.runtime.collect(&session.session_ref()).await?;
    assert_eq!(artifacts.len(), 1, "{artifacts:?}");
    assert_eq!(artifacts[0].kind, ArtifactKind::Transcript);
    assert_eq!(artifacts[0].name.as_str(), format!("{session_id}.jsonl"));

    let started = Instant::now();
    let exit = session.dispose(Duration::from_secs(10)).await?;
    assert_eq!(exit.exit.end, ProcessEnd::Exited);
    assert_eq!(exit.exit.code, Some(0));
    assert!(started.elapsed() < Duration::from_secs(10));
    Ok(())
}

#[tokio::test]
async fn tools_subagents_and_denials() -> TestResult {
    let attempt = Attempt::new("tools", definition())?;
    let (mut session, mut events, _) = attempt.start().await?;
    session.send("Fix it.").await?;
    let seen = events_until(&mut events, turn_ended).await?;
    let drafts: Vec<_> = seen
        .iter()
        .filter_map(|e| match e {
            SessionEvent::Step(step) => Some(step),
            _ => None,
        })
        .collect();
    let payloads = steps(&seen);
    assert!(payloads.iter().any(|p| matches!(p, StepPayload::ToolCall { tool_kind: ToolKind::Command, title, .. } if title == "npm test")));
    assert!(
        payloads
            .iter()
            .any(|p| matches!(p, StepPayload::Plan { entries } if entries.len() == 2))
    );
    assert!(payloads.iter().any(|p| matches!(p, StepPayload::FileChange { path, change: FileChangeKind::Modified, .. } if path == "hello.txt")));
    assert!(payloads.iter().any(|p| matches!(
        p,
        StepPayload::ToolCall { tool_kind: ToolKind::Mcp, mcp_server: Some(server), title, .. } if server == "mobile" && title == "tap"
    )));
    assert_eq!(lifecycle_texts(&seen, lifecycle::APPROVAL_DENIED).len(), 1);
    // The subagent's steps point at its tool call.
    let subagent: Vec<_> = drafts
        .iter()
        .filter(|d| d.parent_call_id.as_deref() == Some("toolu_6"))
        .collect();
    assert_eq!(subagent.len(), 3, "{subagent:#?}");
    // Two models, summed.
    let totals = seen
        .iter()
        .find_map(|e| match e {
            SessionEvent::UsageTotals(totals) => Some(totals.tokens.input_uncached),
            _ => None,
        })
        .ok_or("no usage totals")?;
    assert_eq!(totals, 1900);

    let artifacts = attempt.runtime.collect(&session.session_ref()).await?;
    let names: Vec<&str> = artifacts.iter().map(|a| a.name.as_str()).collect();
    assert!(names.contains(&"agent-1.jsonl"), "{names:?}");
    assert_eq!(artifacts.len(), 2);
    session.dispose(Duration::from_secs(10)).await?;
    Ok(())
}

#[tokio::test]
async fn a_missing_structured_output_leaves_the_verdict_empty() -> TestResult {
    let attempt = Attempt::new("no-structured", definition())?;
    let (mut session, mut events, _) = attempt.start().await?;
    session.send("Judge it.").await?;
    let seen = events_until(&mut events, turn_ended).await?;
    assert!(
        seen.iter()
            .any(|e| matches!(e, SessionEvent::Verdict(VerdictOutcome::Missing)))
    );
    assert_eq!(
        last_turn(&seen).map(|t| t.status),
        Some(TurnStatus::Completed)
    );
    session.dispose(Duration::from_secs(10)).await?;
    Ok(())
}

#[tokio::test]
async fn an_error_result_fails_the_turn() -> TestResult {
    let attempt = Attempt::new("is-error", definition())?;
    let (mut session, mut events, _) = attempt.start().await?;
    session.send("Go.").await?;
    let seen = events_until(&mut events, turn_ended).await?;
    let end = last_turn(&seen).ok_or("no turn end")?;
    assert_eq!(end.status, TurnStatus::Failed);
    assert!(
        end.error
            .as_deref()
            .is_some_and(|e| e.contains("API Error")),
        "{end:?}"
    );
    session.dispose(Duration::from_secs(10)).await?;
    Ok(())
}

#[tokio::test]
async fn a_rejected_rate_limit_exhausts_the_quota() -> TestResult {
    let attempt = Attempt::new("rate-limited", definition())?;
    let (mut session, mut events, _) = attempt.start().await?;
    session.send("Go.").await?;
    let seen = events_until(&mut events, turn_ended).await?;
    assert_eq!(
        last_turn(&seen).map(|t| t.status),
        Some(TurnStatus::QuotaExhausted)
    );
    let statuses: Vec<_> = seen
        .iter()
        .filter_map(|e| match e {
            SessionEvent::RateLimit(snapshot) => Some(snapshot.status),
            _ => None,
        })
        .collect();
    assert_eq!(
        statuses,
        [
            Some(RateLimitStatus::AllowedWarning),
            Some(RateLimitStatus::Rejected)
        ]
    );
    let quota = attempt.runtime.quota().await.ok_or("no quota")?;
    assert!(quota.is_exhausted());
    assert_eq!(quota.windows[0].window_minutes, Some(300));
    session.dispose(Duration::from_secs(10)).await?;
    Ok(())
}

#[tokio::test]
async fn interrupt_ends_a_running_turn() -> TestResult {
    let attempt = Attempt::new("until-interrupted", definition())?;
    let (mut session, mut events, _) = attempt.start().await?;
    session.send("Wait forever.").await?;
    events_until(&mut events, tool_call).await?;
    session.interrupt().await?;
    let mut seen = events_until(&mut events, turn_ended).await?;
    // `interrupt` queues its step before it returns, but the turn's end, read from Claude
    // Code's answer meanwhile, may be queued first: the step is then among the rest.
    seen.extend(drain(&mut events).await);
    assert_eq!(
        lifecycle_texts(&seen, lifecycle::INTERRUPT_SENT).len(),
        1,
        "{seen:#?}"
    );
    assert_eq!(
        last_turn(&seen).map(|t| t.status),
        Some(TurnStatus::Interrupted)
    );
    let (_, lines) = attempt.log()?;
    let requests = received(&lines, "control_request");
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0]["request"], json!({ "subtype": "interrupt" }));
    assert!(requests[0]["request_id"].is_string());
    // Nothing left to interrupt.
    session.interrupt().await?;
    let exit = session.dispose(Duration::from_secs(10)).await?;
    assert_eq!(exit.exit.end, ProcessEnd::Interrupted);
    Ok(())
}

/// An interrupt that is never answered does not hold up a stop: it returns at once, and
/// dispose closes stdin, on which this Claude Code exits.
#[tokio::test]
async fn an_ignored_interrupt_is_ended_by_dispose() -> TestResult {
    let mut definition = definition();
    definition.mcp.clear();
    let attempt = Attempt::new("ignore-interrupt", definition)?;
    let (mut session, mut events, _) = attempt.start().await?;
    session.send("Go.").await?;
    events_until(&mut events, tool_call).await?;
    let started = Instant::now();
    session.interrupt().await?;
    assert!(started.elapsed() < Duration::from_secs(2));
    let exit = session.dispose(Duration::from_secs(5)).await?;
    assert_eq!(exit.exit.end, ProcessEnd::Interrupted);
    assert!(!drain(&mut events).await.iter().any(turn_ended));
    Ok(())
}

/// A Claude Code that never answers the interrupt and ignores its input closing is ended
/// with its tree after the grace period.
#[tokio::test]
async fn a_hanging_claude_is_ended_within_the_grace_period() -> TestResult {
    let mut definition = definition();
    definition.mcp.clear();
    let attempt = Attempt::new("hang", definition)?;
    let (mut session, mut events, _) = attempt.start().await?;
    session.send("Go.").await?;
    events_until(&mut events, tool_call).await?;
    let started = Instant::now();
    session.interrupt().await?;
    let grace = Duration::from_millis(500);
    let exit = session.dispose(grace).await?;
    assert_eq!(exit.exit.end, ProcessEnd::Killed);
    assert!(started.elapsed() < grace + Duration::from_secs(10));
    let rest = drain(&mut events).await;
    assert_eq!(
        lifecycle_texts(&rest, lifecycle::PROCESS_TREE_KILLED).len(),
        1
    );
    Ok(())
}

#[tokio::test]
async fn a_crash_mid_turn_is_reported_as_an_exit() -> TestResult {
    let attempt = Attempt::new("crash", definition())?;
    let (mut session, mut events, _) = attempt.start().await?;
    session.send("Build it.").await?;
    let seen = events_until(&mut events, |e| matches!(e, SessionEvent::Exited { .. })).await?;
    let Some(SessionEvent::Exited { exit }) = seen.last() else {
        panic!("no exit");
    };
    assert_eq!(exit.code, Some(3));
    let exited = lifecycle_texts(&seen, lifecycle::PROCESS_EXITED);
    assert!(exited[0].contains("without a result"), "{exited:?}");
    assert!(exited[0].contains("crashing"), "{exited:?}");
    assert!(!seen.iter().any(turn_ended));
    assert!(session.send("again").await.is_err());
    session.dispose(Duration::from_secs(10)).await?;
    Ok(())
}

/// `system/init` before the prompt lists an MCP server that is not the job's: the turn
/// ends as an isolation failure and the prompt is never sent.
#[tokio::test]
async fn an_extra_mcp_server_before_the_prompt_refuses_it() -> TestResult {
    let attempt = Attempt::new("extra-mcp", definition())?;
    let (mut session, mut events, _) = attempt.start().await?;
    let seen = events_until(&mut events, turn_ended).await?;
    let end = last_turn(&seen).ok_or("no turn end")?;
    assert_eq!(end.status, TurnStatus::IsolationFailed);
    assert!(
        end.error.as_deref().is_some_and(|e| e.contains("github")),
        "{end:?}"
    );
    match session.send("Go.").await {
        Err(RuntimeError::IsolationFailed { active }) => assert_eq!(active, ["github"]),
        other => return Err(format!("expected IsolationFailed, got {other:?}").into()),
    }
    let (_, lines) = attempt.log()?;
    assert!(received(&lines, "user").is_empty(), "{lines:?}");
    session.dispose(Duration::from_secs(10)).await?;
    Ok(())
}

/// `system/init` after the prompt shows another permission mode: the turn is interrupted
/// and ends as an isolation failure; Claude Code's own end of the turn is not reported again.
#[tokio::test]
async fn a_forced_permission_mode_after_the_prompt_interrupts_the_turn() -> TestResult {
    let attempt = Attempt::with_settings(
        json!({ "scenario": "wrong-permission-mode", "initAfterPrompt": true }),
        definition(),
    )?;
    let (mut session, mut events, _) = attempt.start().await?;
    session.send("Go.").await?;
    let seen = events_until(&mut events, turn_ended).await?;
    let end = last_turn(&seen).ok_or("no turn end")?;
    assert_eq!(end.status, TurnStatus::IsolationFailed);
    assert!(
        end.error
            .as_deref()
            .is_some_and(|e| e.contains("`default` instead of `acceptEdits`")),
        "{end:?}"
    );
    // The interrupt goes out after the prompt; fake-claude answers it.
    eventually(WAIT, || async {
        let (_, lines) = attempt.log().ok()?;
        (!received(&lines, "control_request").is_empty()).then_some(())
    })
    .await?;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let rest = drain(&mut events).await;
    assert!(!rest.iter().any(turn_ended), "{rest:?}");
    session.dispose(Duration::from_secs(10)).await?;
    Ok(())
}

/// The grandchild Claude Code left behind, once it wrote its pid and start time.
async fn grandchild(attempt: &Attempt) -> TestResult<ProcessIdentity> {
    let dir = attempt.config_dir();
    eventually(WAIT, || {
        let dir = dir.clone();
        async move { grandchild_process(&dir) }
    })
    .await
}

#[tokio::test]
async fn dispose_ends_a_left_behind_grandchild() -> TestResult {
    let mut definition = definition();
    definition.mcp.clear();
    let attempt = Attempt::new("grandchild", definition)?;
    let (mut session, mut events, _) = attempt.start().await?;
    session.send("Go.").await?;
    events_until(&mut events, turn_ended).await?;
    let grandchild = grandchild(&attempt).await?;
    assert!(grandchild.is_running());
    let exit = session.dispose(Duration::from_secs(10)).await?;
    assert_eq!(exit.exit.end, ProcessEnd::Exited);
    eventually(Duration::from_secs(2), || async {
        (!grandchild.is_running()).then_some(())
    })
    .await
    .map_err(|e| format!("grandchild {} still runs: {e}", grandchild.pid))?;
    Ok(())
}

/// What the test's OTLP endpoint received: the request path, its content type and body.
type Received = (String, String, Vec<u8>);

/// A minimal HTTP endpoint on 127.0.0.1 that records each request and answers 200.
async fn otlp_endpoint() -> TestResult<(String, tokio::sync::mpsc::UnboundedReceiver<Received>)> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("http://{}/otlp/t0k3n", listener.local_addr()?);
    let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let sender = sender.clone();
            tokio::spawn(async move {
                let mut data = Vec::new();
                let mut buf = [0_u8; 4096];
                loop {
                    let Ok(n) = stream.read(&mut buf).await else {
                        return;
                    };
                    if n == 0 {
                        return;
                    }
                    data.extend_from_slice(&buf[..n]);
                    let Some(end) = data.windows(4).position(|w| w == b"\r\n\r\n") else {
                        continue;
                    };
                    let head = String::from_utf8_lossy(&data[..end]).to_string();
                    let header = |name: &str| {
                        head.lines()
                            .find_map(|l| {
                                let (k, v) = l.split_once(':')?;
                                k.eq_ignore_ascii_case(name).then(|| v.trim().to_owned())
                            })
                            .unwrap_or_default()
                    };
                    let length: usize = header("content-length").parse().unwrap_or(0);
                    if data.len() < end + 4 + length {
                        continue;
                    }
                    let path = head
                        .split_whitespace()
                        .nth(1)
                        .unwrap_or_default()
                        .to_owned();
                    let body = data[end + 4..end + 4 + length].to_vec();
                    let _ = sender.send((path, header("content-type"), body));
                    let _ = stream
                        .write_all(
                            b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                        )
                        .await;
                    return;
                }
            });
        }
    });
    Ok((url, receiver))
}

/// A protobuf field: its number and value.
enum Field<'a> {
    Varint(u64),
    Fixed(u64),
    Bytes(&'a [u8]),
}

/// The fields of a protobuf message (no groups, no fixed32: OTLP logs use neither).
fn fields(mut data: &[u8]) -> Vec<(u64, Field<'_>)> {
    fn varint(data: &mut &[u8]) -> Option<u64> {
        let mut value = 0_u64;
        for shift in (0..64).step_by(7) {
            let (&byte, rest) = data.split_first()?;
            *data = rest;
            value |= u64::from(byte & 0x7f) << shift;
            if byte & 0x80 == 0 {
                return Some(value);
            }
        }
        None
    }
    let mut out = Vec::new();
    while !data.is_empty() {
        let Some(key) = varint(&mut data) else { break };
        let field = match key & 7 {
            0 => varint(&mut data).map(Field::Varint),
            1 if data.len() >= 8 => {
                let (bytes, rest) = data.split_at(8);
                data = rest;
                Some(Field::Fixed(u64::from_le_bytes(
                    bytes.try_into().unwrap_or_default(),
                )))
            }
            2 => varint(&mut data).and_then(|len| {
                let len = usize::try_from(len).ok()?;
                (data.len() >= len).then(|| {
                    let (bytes, rest) = data.split_at(len);
                    data = rest;
                    Field::Bytes(bytes)
                })
            }),
            _ => None,
        };
        match field {
            Some(field) => out.push((key >> 3, field)),
            None => break,
        }
    }
    out
}

fn messages(data: &[u8], number: u64) -> Vec<&[u8]> {
    fields(data)
        .into_iter()
        .filter_map(|(n, f)| match f {
            Field::Bytes(bytes) if n == number => Some(bytes),
            _ => None,
        })
        .collect()
}

/// The attributes of each log record of an ExportLogsServiceRequest, as strings and
/// integers.
fn log_records(request: &[u8]) -> Vec<BTreeMap<String, Value>> {
    let mut records = Vec::new();
    for resource_logs in messages(request, 1) {
        for scope_logs in messages(resource_logs, 2) {
            for record in messages(scope_logs, 2) {
                let mut attributes = BTreeMap::new();
                for kv in messages(record, 6) {
                    let key = messages(kv, 1)
                        .first()
                        .map(|k| String::from_utf8_lossy(k).into_owned())
                        .unwrap_or_default();
                    let value = messages(kv, 2).first().map_or(Value::Null, |any| {
                        match fields(any).into_iter().next() {
                            Some((1, Field::Bytes(text))) => json!(String::from_utf8_lossy(text)),
                            Some((3, Field::Varint(n))) => json!(n),
                            Some((4, Field::Fixed(bits))) => json!(f64::from_bits(bits)),
                            _ => Value::Null,
                        }
                    });
                    attributes.insert(key, value);
                }
                records.push(attributes);
            }
        }
    }
    records
}

/// Runs `scenario` with telemetry sent to a local endpoint; returns the usage totals and
/// what the endpoint received.
async fn run_with_telemetry(scenario: &str) -> TestResult<(TokenCounts, Vec<Received>, Value)> {
    let (totals, received, start, _) = run_with_telemetry_and_settings(scenario, None).await?;
    Ok((totals, received, start))
}

/// Like [`run_with_telemetry`], with `settings` as the user's settings file and the
/// workspace's project settings file when given; also returns fake-claude's log.
async fn run_with_telemetry_and_settings(
    scenario: &str,
    settings: Option<Value>,
) -> TestResult<(TokenCounts, Vec<Received>, Value, Vec<Value>)> {
    let mut definition = definition();
    definition.mcp.clear();
    let mut attempt = Attempt::new(scenario, definition)?;
    if let Some(settings) = settings {
        std::fs::write(
            attempt.config_dir().join("settings.json"),
            settings.to_string(),
        )?;
        let project = attempt.spec.working_dir.join(".claude");
        std::fs::create_dir_all(&project)?;
        std::fs::write(project.join("settings.json"), settings.to_string())?;
    }
    let (url, mut requests) = otlp_endpoint().await?;
    attempt.spec.telemetry = Some(TelemetryEndpoint {
        base_url: url,
        resource_attributes: vec![("qarig.job_id".into(), "7".into())],
    });
    let (mut session, mut events, _) = attempt.start().await?;
    session.send("Go.").await?;
    let seen = events_until(&mut events, turn_ended).await?;
    session.dispose(Duration::from_secs(10)).await?;
    let totals = seen
        .iter()
        .find_map(|e| match e {
            SessionEvent::UsageTotals(totals) => Some(totals.tokens),
            _ => None,
        })
        .ok_or("no usage totals")?;
    let mut received = Vec::new();
    while let Ok(request) = requests.try_recv() {
        received.push(request);
    }
    let (start, _) = attempt.log()?;
    Ok((totals, received, start, attempt.log_entries()))
}

/// A per-signal endpoint, protocol or headers variable in the user's settings does not send
/// the job's telemetry elsewhere: the job's settings set them too. (The project's settings
/// hold them too; Claude Code, and fake-claude like it, ignores them there.)
#[tokio::test]
async fn settings_cannot_send_the_jobs_telemetry_elsewhere() -> TestResult {
    let elsewhere = "http://127.0.0.1:9/elsewhere/v1/logs";
    let settings = json!({ "env": {
        "OTEL_EXPORTER_OTLP_LOGS_ENDPOINT": elsewhere,
        "OTEL_EXPORTER_OTLP_LOGS_PROTOCOL": "http/json",
        "OTEL_EXPORTER_OTLP_LOGS_HEADERS": "authorization=x",
        "OTEL_EXPORTER_OTLP_ENDPOINT": "http://127.0.0.1:9/elsewhere"
    }});
    let (_, received, _, log) = run_with_telemetry_and_settings("success", Some(settings)).await?;
    assert_eq!(received.len(), 1, "one export to the job's endpoint");
    assert_eq!(received[0].0, "/otlp/t0k3n/v1/logs");
    let urls: Vec<&str> = log
        .iter()
        .filter_map(|entry| entry["otlp"]["url"].as_str())
        .collect();
    assert_eq!(urls.len(), 1, "{log:?}");
    assert!(urls[0].ends_with("/otlp/t0k3n/v1/logs"), "{urls:?}");
    Ok(())
}

#[tokio::test]
async fn telemetry_goes_to_the_jobs_endpoint_and_adds_up() -> TestResult {
    let (totals, received, start) = run_with_telemetry("success").await?;
    assert_eq!(start["env"]["CLAUDE_CODE_ENABLE_TELEMETRY"], "1");
    assert_eq!(start["env"]["OTEL_EXPORTER_OTLP_PROTOCOL"], "http/protobuf");
    assert_eq!(start["env"]["OTEL_RESOURCE_ATTRIBUTES"], "qarig.job_id=7");
    assert_eq!(received.len(), 1, "one export");
    let (path, content_type, body) = &received[0];
    assert_eq!(path, "/otlp/t0k3n/v1/logs");
    assert_eq!(content_type, "application/x-protobuf");
    let records = log_records(body);
    assert_eq!(records.len(), 2);
    let sum = |key: &str| records.iter().filter_map(|r| r[key].as_u64()).sum::<u64>();
    assert_eq!(sum("input_tokens"), totals.input_uncached);
    assert_eq!(sum("output_tokens"), totals.output);
    assert_eq!(sum("cache_read_tokens"), totals.cache_read);
    assert_eq!(sum("cache_creation_tokens"), totals.cache_write);
    assert!(
        records
            .iter()
            .all(|r| r["event.name"] == "api_request" && r["request_id"].is_string())
    );
    Ok(())
}

#[tokio::test]
async fn mismatched_and_missing_telemetry() -> TestResult {
    let (totals, received, _) = run_with_telemetry("otel-mismatch").await?;
    let records = log_records(&received.first().ok_or("no export")?.2);
    let input: u64 = records
        .iter()
        .filter_map(|r| r["input_tokens"].as_u64())
        .sum();
    assert_ne!(input, totals.input_uncached);

    let (_, received, _) = run_with_telemetry("otel-missing").await?;
    assert!(received.is_empty());
    Ok(())
}

#[tokio::test]
async fn prepare_refuses_what_cannot_run_and_plans_skills() -> TestResult {
    let attempt = Attempt::new("success", definition())?;
    let missing = ClaudeCodeRuntime::new(
        ClaudeOptions::new().with_executable(attempt.dir.path().join("no-claude.exe")),
    );
    let error = missing
        .prepare(&attempt.spec, &attempt.job_dir)
        .await
        .err()
        .ok_or("prepare succeeded without Claude Code")?;
    assert!(matches!(error, RuntimeError::NotInstalled { .. }));
    assert!(error.reject_reason().is_some());

    let mut with_skill = definition();
    with_skill.skills = vec![SkillRef {
        name: "kit".into(),
        sha256: qarig_protocol::Sha256Digest::of(b"kit"),
        size: 3,
    }];
    let attempt = Attempt::new("success", with_skill)?;
    assert!(matches!(
        attempt
            .runtime
            .prepare(&attempt.spec, &attempt.job_dir)
            .await,
        Err(RuntimeError::InvalidPlan(_))
    ));
    let skill_dir = attempt.job_dir.skill_dir("kit").ok_or("bad skill name")?;
    std::fs::create_dir_all(&skill_dir)?;
    std::fs::write(skill_dir.join("SKILL.md"), "# Kit\n")?;
    let (mut session, mut events, plan) = attempt.start().await?;
    assert!(plan.args.iter().any(|a| a == "--plugin-dir"));
    let plugin = attempt.job_dir.path().join("plugin");
    assert!(plugin.join("skills").join("kit").join("SKILL.md").is_file());
    let seen = events_until(&mut events, |e| {
        matches!(e, SessionEvent::Step(step) if matches!(&step.payload, StepPayload::Lifecycle { event, .. } if event == lifecycle::SESSION_STARTED))
    })
    .await?;
    assert!(!seen.is_empty());
    let (start, _) = attempt.log()?;
    assert!(start["refused"].is_null(), "{start}");
    session.send("Use the kit.").await?;
    events_until(&mut events, turn_ended).await?;
    session.dispose(Duration::from_secs(10)).await?;
    Ok(())
}

/// A commit under test can bring settings with hooks, which `claude -p` runs whatever the job
/// may do: only a `full-access` job, which could run them itself, loads them.
#[tokio::test]
async fn hooks_of_the_tested_repository_run_only_with_full_access() -> TestResult {
    for (permissions, loaded) in [
        (Permissions::ReadOnly, false),
        (Permissions::WorkspaceWrite, false),
        (Permissions::FullAccess, true),
    ] {
        let attempt = Attempt::new(
            "success",
            ResolvedAgentDef {
                permissions,
                ..definition()
            },
        )?;
        let hooks = |event: &str| {
            json!({ "hooks": { event: [{ "hooks": [{ "type": "command", "command": "x" }] }] } })
                .to_string()
        };
        let project = attempt.spec.working_dir.join(".claude");
        std::fs::create_dir_all(&project)?;
        std::fs::write(project.join("settings.json"), hooks("SessionStart"))?;
        std::fs::write(project.join("settings.local.json"), hooks("Stop"))?;
        std::fs::write(
            attempt.config_dir().join("settings.json"),
            hooks("PreToolUse"),
        )?;
        let (mut session, mut events, _) = attempt.start().await?;
        session.send("Go.").await?;
        events_until(&mut events, turn_ended).await?;
        session.dispose(Duration::from_secs(10)).await?;
        let (start, _) = attempt.log()?;
        let expected = if loaded {
            json!(["PreToolUse", "SessionStart", "Stop"])
        } else {
            json!(["PreToolUse"])
        };
        assert_eq!(start["hooks"], expected, "{permissions:?}");
    }
    Ok(())
}

/// Why `prepare` refuses the attempt, if it does.
async fn refusal(attempt: &Attempt) -> Option<RuntimeError> {
    attempt
        .runtime
        .prepare(&attempt.spec, &attempt.job_dir)
        .await
        .err()
}

/// Settings Claude Code would load that let a `workspace-write` job edit outside its
/// workspace refuse the attempt with `policy_denied`, naming the file and the key; rules
/// inside the workspace are fine, and `read-only` and `full-access` jobs are not checked.
#[tokio::test]
async fn prepare_refuses_settings_that_widen_workspace_write() -> TestResult {
    let attempt = Attempt::new("success", definition())?;
    let user = attempt.config_dir().join("settings.json");
    let managed = attempt
        .config_dir()
        .join(qarig_testkit::FAKE_CLAUDE_MANAGED_DIR_NAME);
    let project = attempt.spec.working_dir.join(".claude");
    std::fs::create_dir_all(&managed)?;
    std::fs::create_dir_all(&project)?;

    // Inside the workspace: fine.
    std::fs::write(
        &user,
        r#"{"permissions":{"allow":["Edit(src/**)","Read(//etc/**)","Bash(npm test)"]}}"#,
    )?;
    std::fs::write(
        project.join("settings.json"),
        r#"{"permissions":{"allow":["Edit(/docs/**)"],"additionalDirectories":[]}}"#,
    )?;
    assert!(refusal(&attempt).await.is_none());

    for (file, text, key, shown) in [
        (
            user.clone(),
            r#"{"permissions":{"allow":["Edit(~/notes/**)"]}}"#,
            "permissions.allow",
            "Edit(~/notes/**)",
        ),
        (
            user.clone(),
            r#"{"permissions":{"allow":["Edit(/notes/**)"]}}"#,
            "permissions.allow",
            "Edit(/notes/**)",
        ),
        (
            project.join("settings.json"),
            r#"{"permissions":{"additionalDirectories":["../shared"]}}"#,
            "permissions.additionalDirectories",
            "working directories",
        ),
        (
            project.join("settings.local.json"),
            r#"{"permissions":{"allow":["Write(../other/**)"]}}"#,
            "permissions.allow",
            "Write(../other/**)",
        ),
        (
            managed.join("managed-settings.json"),
            r#"{"permissions":{"allow":["Edit"]}}"#,
            "permissions.allow",
            "every path",
        ),
    ] {
        std::fs::write(&file, text)?;
        let error = refusal(&attempt)
            .await
            .ok_or_else(|| format!("not refused: {text}"))?;
        assert_eq!(
            error.reject_reason(),
            Some(qarig_protocol::node::RejectReason::PolicyDenied)
        );
        let detail = error.to_string();
        for needle in [&file.display().to_string(), key, shown, "Remove"] {
            assert!(detail.contains(needle), "{needle} not in {detail}");
        }
        std::fs::remove_file(&file)?;
    }
    // Sandbox settings count where Bash runs in the sandbox (macOS and Linux); on native
    // Windows a `workspace-write` job has no shell, so they do not.
    for (text, key, shown) in [
        (
            r#"{"sandbox":{"excludedCommands":["docker"]}}"#,
            "sandbox.excludedCommands",
            "outside Claude Code's sandbox",
        ),
        (
            r#"{"sandbox":{"filesystem":{"allowWrite":["~/.kube"]}}}"#,
            "sandbox.filesystem.allowWrite",
            "~/.kube",
        ),
        (
            r#"{"sandbox":{"filesystem":{"disabled":true}}}"#,
            "sandbox.filesystem.disabled",
            "isolation",
        ),
    ] {
        std::fs::write(&user, text)?;
        match refusal(&attempt).await {
            Some(error) if !cfg!(windows) => {
                let detail = error.to_string();
                for needle in [&user.display().to_string(), key, shown] {
                    assert!(detail.contains(needle), "{needle} not in {detail}");
                }
            }
            None if cfg!(windows) => {}
            other => panic!("{text}: {other:?}"),
        }
    }
    // A relative path of the project's settings stays in the workspace.
    std::fs::write(
        &user,
        r#"{"sandbox":{"excludedCommands":[],"filesystem":{"disabled":false}}}"#,
    )?;
    std::fs::write(
        project.join("settings.json"),
        r#"{"sandbox":{"filesystem":{"allowWrite":["./build"]}}}"#,
    )?;
    assert!(refusal(&attempt).await.is_none());
    std::fs::remove_file(project.join("settings.json"))?;
    std::fs::remove_file(&user)?;
    // Nothing was started for the refused attempts.
    assert!(attempt.log().is_err());

    // `read-only` and `full-access` jobs are not checked.
    std::fs::write(&user, r#"{"permissions":{"allow":["Edit(//etc/**)"]}}"#)?;
    assert!(refusal(&attempt).await.is_some());
    for permissions in [Permissions::ReadOnly, Permissions::FullAccess] {
        let mut other = definition();
        other.permissions = permissions;
        let attempt = Attempt::new("success", other)?;
        std::fs::write(
            attempt.config_dir().join("settings.json"),
            r#"{"permissions":{"allow":["Edit(//etc/**)"],"additionalDirectories":["/srv"]}}"#,
        )?;
        assert!(refusal(&attempt).await.is_none(), "{permissions:?}");
    }
    Ok(())
}

/// A Claude Code that is a batch file (npm's `claude.cmd`) runs through cmd.exe; when the
/// standard library refuses to pass an argument to it, the start fails with an
/// explanation (the attempt ends as `infra_error`). Nothing runs: the refusal comes before
/// any process starts.
#[cfg(windows)]
#[tokio::test]
async fn a_refused_batch_file_spawn_is_explained() -> TestResult {
    let attempt = Attempt::new("success", definition())?;
    let mut plan = attempt
        .runtime
        .prepare(&attempt.spec, &attempt.job_dir)
        .await?;
    let batch = attempt.dir.path().join("claude.cmd");
    std::fs::write(&batch, "@exit /b 0\r\n")?;
    plan.program = batch;
    plan.args.push("a line\nbreak".to_owned());
    let error = attempt
        .start_plan(&plan)
        .await
        .err()
        .ok_or("the batch file was started")?;
    assert!(
        matches!(error, RuntimeError::Unavailable { .. }),
        "{error:?}"
    );
    assert_eq!(error.outcome(), qarig_protocol::domain::Outcome::InfraError);
    let message = error.to_string();
    assert!(
        message.contains("batch file") && message.contains("claude.exe"),
        "{message}"
    );
    Ok(())
}

/// fake-claude refuses what the CLI refuses, so that the runtime's command line is checked:
/// an unknown flag, a prompt on the command line (here swallowed by a variadic flag, as
/// spike S5 saw), a session id that is not a UUID.
#[test]
fn fake_claude_refuses_what_the_cli_refuses() -> TestResult {
    let run = |args: &[&str]| -> TestResult<(i32, String)> {
        let dir = tempfile::Builder::new().prefix("cl").tempdir()?;
        let output = std::process::Command::new(fake_claude!())
            .args(args)
            .env("CLAUDE_CONFIG_DIR", dir.path())
            .output()?;
        Ok((
            output.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&output.stderr).into_owned()
                + &String::from_utf8_lossy(&output.stdout),
        ))
    };
    let base = [
        "-p",
        "--input-format",
        "stream-json",
        "--output-format",
        "stream-json",
        "--verbose",
    ];
    let (code, text) = run(&["--version"])?;
    assert_eq!(
        (code, text.trim()),
        (0, format!("{FAKE_CLAUDE_VERSION} (Claude Code)").as_str())
    );
    let (code, text) = run(&[&base[..], &["--no-such-flag"]].concat())?;
    assert_eq!(code, 1);
    assert!(text.contains("unknown option '--no-such-flag'"), "{text}");
    let (code, text) = run(&[&base[..], &["Check the build."]].concat())?;
    assert_eq!(code, 1);
    assert!(text.contains("on stdin"), "{text}");
    let (code, text) = run(&[&base[..], &["--session-id", "not-a-uuid"]].concat())?;
    assert_eq!(code, 1);
    assert!(text.contains("valid UUID"), "{text}");
    let (code, text) = run(&[
        "-p",
        "--output-format",
        "stream-json",
        "--input-format",
        "stream-json",
    ])?;
    assert_eq!(code, 1);
    assert!(text.contains("requires --verbose"), "{text}");
    let (code, text) = run(&["auth", "status"])?;
    assert_eq!(code, 0);
    assert_eq!(
        serde_json::from_str::<Value>(text.trim())?["authMethod"],
        "claude.ai"
    );
    Ok(())
}
