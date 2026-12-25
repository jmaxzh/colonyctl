//! The Codex runtime driven like the node drives it (prepare, write the plan, resolve
//! secrets, start, send, consume events, dispose), against `fake-codex` processes. No
//! real Codex, no network, no login.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use colonyctl_platform::{AttemptMarker, ProcessIdentity};
use colonyctl_protocol::domain::{
    AgentDefSnapshot, Effort, Permissions, ResolvedAgentDef, RuntimeId, SnapshotMcpServer,
    SnapshotRequirements, VerdictMode,
};
use colonyctl_protocol::ids::{AgentName, AttemptNo, JobId, LeaseEpoch, TaskId};
use colonyctl_protocol::node::{ArtifactKind, ProcessEnd};
use colonyctl_protocol::steps::{FileChangeKind, StepPayload, ToolKind, ToolStatus, lifecycle};
use colonyctl_protocol::usage::TokenCounts;
use colonyctl_runtimes::archive::read_archive;
use colonyctl_runtimes::io::VerdictOutcome;
use colonyctl_runtimes::{
    AgentSession, ApprovalPolicy, BillingMode, CodexOptions, CodexRuntime, EventSink, JobDir,
    JobSpec, LaunchPlan, LoginState, RawArchive, RawHeader, Redactor, Runtime, RuntimeError,
    SessionEvent, TurnEnd, TurnStatus,
};
use colonyctl_testkit::{
    FAKE_CODEX_LOG_FILE_NAME, FAKE_CODEX_VERSION, TestResult, eventually, fake_codex,
    fake_codex_options, grandchild_process, write_fake_codex_scenario,
};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::sync::mpsc::Receiver;

const SECRET: &str = "tok-secret-4711";
const WAIT: Duration = Duration::from_secs(30);

/// One attempt in a temporary directory: `codex/` (`CODEX_HOME`), `work/`, `data/`.
struct Attempt {
    dir: TempDir,
    runtime: CodexRuntime,
    spec: JobSpec,
    job_dir: JobDir,
}

fn definition() -> ResolvedAgentDef {
    ResolvedAgentDef {
        runtime: RuntimeId::Codex,
        model: Some("gpt-test".into()),
        effort: Some(Effort::new("low")),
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

/// A node instance id of the test's own, as each node has one: attempt markers must be
/// unique on the machine, since on Unix ending an attempt also ends every process that
/// carries its marker, and these tests run in parallel.
fn test_instance(dir: &TempDir) -> String {
    let name = dir.path().file_name().unwrap_or_default().to_string_lossy();
    format!("test-node-{name}")
}

impl Attempt {
    fn new(scenario: &str, definition: ResolvedAgentDef) -> TestResult<Self> {
        let dir = tempfile::Builder::new().prefix("cx").tempdir()?;
        let codex = dir.path().join("codex");
        let work = dir.path().join("work");
        std::fs::create_dir_all(&codex)?;
        std::fs::create_dir_all(&work)?;
        // Resolved, as the node passes it: macOS's temporary directory is a symbolic link.
        let work = colonyctl_platform::paths::plain(&std::fs::canonicalize(&work)?);
        write_fake_codex_scenario(&codex, scenario)?;
        // A server from the user's own configuration: the runtime must switch it off.
        std::fs::write(
            codex.join("config.toml"),
            "[mcp_servers.node_repl]\ncommand = \"node\"\n",
        )?;
        let runtime = CodexRuntime::new(fake_codex_options(&fake_codex!(), &codex));
        let lease_epoch = LeaseEpoch::new(3);
        let spec = JobSpec {
            job: JobId::new(7),
            task: TaskId::new("cli:1"),
            attempt: AttemptNo::FIRST,
            lease_epoch,
            agent: AgentDefSnapshot::new(AgentName::new("tester"), false, definition)?,
            prompt: "Check the build.".into(),
            working_dir: work,
            telemetry: None,
            timeout: None,
            marker: AttemptMarker::new(&test_instance(&dir), lease_epoch.get()),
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

    fn codex_home(&self) -> PathBuf {
        self.dir.path().join("codex")
    }

    /// Prepares and starts the attempt as the node does.
    async fn start(
        &self,
    ) -> Result<(Box<dyn AgentSession>, Receiver<SessionEvent>, LaunchPlan), RuntimeError> {
        let plan = self.runtime.prepare(&self.spec, &self.job_dir).await?;
        self.job_dir.write_plan(&plan)?;
        let redactor = Redactor::default();
        let secrets = |name: &str| (name == "MOBILE_TOKEN").then(|| SECRET.to_owned());
        let resolved = plan.resolve_secrets(&secrets, &redactor)?;
        let archive = RawArchive::create(
            &self.job_dir.raw_archive(),
            &RawHeader::new(
                self.spec.job,
                self.spec.attempt,
                self.spec.lease_epoch,
                RuntimeId::Codex,
            ),
            redactor.clone(),
        )?;
        let (events, receiver) = EventSink::channel(1024);
        let io = colonyctl_runtimes::SessionIo {
            events,
            archive,
            approvals: ApprovalPolicy::for_job(&self.spec),
            redactor,
        };
        let session = self.runtime.start(resolved, io).await?;
        Ok((session, receiver, plan))
    }

    /// What fake-codex logged: its start entry, then every message it received.
    fn log(&self) -> TestResult<(Value, Vec<Value>)> {
        let text = std::fs::read_to_string(self.codex_home().join(FAKE_CODEX_LOG_FILE_NAME))?;
        let lines = text
            .lines()
            .map(serde_json::from_str::<Value>)
            .collect::<Result<Vec<_>, _>>()?;
        // The job's Codex is the last one started (short-lived app-servers answer
        // `config/read` before it).
        let at = lines
            .iter()
            .rposition(|l| l["argv"].is_array())
            .ok_or("empty log")?;
        let start = lines[at].clone();
        Ok((
            start,
            lines[at + 1..].iter().map(|l| l["recv"].clone()).collect(),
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

fn methods(received: &[Value]) -> Vec<&str> {
    received
        .iter()
        .filter_map(|m| m["method"].as_str())
        .collect()
}

#[tokio::test]
async fn detect_and_quota_use_short_lived_app_servers() -> TestResult {
    let attempt = Attempt::new("success", definition())?;
    let info = attempt.runtime.detect().await;
    assert!(info.installed, "{info:?}");
    assert_eq!(info.version.as_deref(), Some(FAKE_CODEX_VERSION));
    assert_eq!(info.login, LoginState::LoggedIn);
    assert_eq!(info.billing, BillingMode::Subscription);
    assert_eq!(info.executable, Some(fake_codex!()));
    assert!(info.warnings.is_empty(), "{:?}", info.warnings);
    // The account's e-mail address goes nowhere.
    assert!(!format!("{info:?}").contains("example.test"));

    let quota = attempt.runtime.quota().await.ok_or("no quota")?;
    assert_eq!(quota.plan.as_deref(), Some("pro"));
    assert_eq!(quota.windows.len(), 2);
    assert_eq!(quota.highest_used_percent(), Some(42.0));
    assert!(!quota.is_exhausted());

    // Each question is a short-lived app-server of its own.
    let text = std::fs::read_to_string(attempt.codex_home().join(FAKE_CODEX_LOG_FILE_NAME))?;
    let received = text
        .lines()
        .map(serde_json::from_str::<Value>)
        .collect::<Result<Vec<_>, _>>()?
        .into_iter()
        .map(|l| l["recv"].clone())
        .collect::<Vec<_>>();
    let methods = methods(&received);
    assert!(methods.contains(&"account/read"));
    assert!(methods.contains(&"account/rateLimits/read"));
    Ok(())
}

#[tokio::test]
async fn a_successful_turn_end_to_end() -> TestResult {
    let attempt = Attempt::new("success", definition())?;
    let (mut session, mut events, plan) = attempt.start().await?;
    assert_eq!(session.session_id().as_str(), "thr_fake");
    session.send(&attempt.spec.prompt).await?;
    let seen = events_until(&mut events, turn_ended).await?;

    assert!(matches!(seen[0], SessionEvent::Spawned { .. }));
    let SessionEvent::SessionStarted {
        session_id,
        runtime_version,
        transcript,
    } = &seen[1]
    else {
        panic!("expected SessionStarted, got {:?}", seen[1]);
    };
    assert_eq!(session_id.as_str(), "thr_fake");
    assert_eq!(runtime_version.as_deref(), Some(FAKE_CODEX_VERSION));
    assert!(transcript.as_ref().is_some_and(|t| t.is_file()));

    // What the session reports once it is isolated, for `session_info` and the
    // environment fingerprint.
    let details = seen
        .iter()
        .find_map(|e| match e {
            SessionEvent::SessionInfo(details) => Some(details),
            _ => None,
        })
        .ok_or("no SessionInfo")?;
    assert_eq!(details.cli_version.as_deref(), Some(FAKE_CODEX_VERSION));
    assert_eq!(details.model.as_deref(), Some("gpt-test"));
    assert_eq!(details.billing, Some(BillingMode::Subscription));
    assert_eq!(details.account_id, None);
    let active = details.active_mcp.as_ref().ok_or("no active servers")?;
    assert_eq!(
        active.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(),
        ["mobile"]
    );
    let report = Value::Object(details.report.clone().ok_or("no report")?);
    let listed: Vec<&str> = report["mcpServers"]
        .as_array()
        .ok_or("no servers in the report")?
        .iter()
        .filter_map(|s| s["name"].as_str())
        .collect();
    assert_eq!(listed, ["mobile", "node_repl"], "{report}");
    let digest = report["effectiveConfigSha256"]
        .as_str()
        .ok_or("no digest")?;
    assert_eq!(digest.len(), 64, "{report}");
    let text = report.to_string();
    let home = attempt.dir.path().to_string_lossy().replace('\\', "\\\\");
    assert!(!text.contains(&home), "{text}");
    assert!(!text.contains(SECRET), "{text}");

    let payloads = steps(&seen);
    assert!(payloads.iter().any(
        |p| matches!(p, StepPayload::Thinking { text } if text == "Thinking about the task.")
    ));
    assert!(payloads.iter().any(|p| matches!(
        p,
        StepPayload::ToolCall { tool_kind: ToolKind::Command, title, .. } if title == "echo hello"
    )));
    assert!(payloads.iter().any(|p| matches!(
        p,
        StepPayload::ToolResult { status: ToolStatus::Completed, exit_code: Some(0), output, .. } if output == "hello\n"
    )));
    assert!(payloads.iter().any(|p| matches!(
        p,
        StepPayload::FileChange { path, change: FileChangeKind::Added, .. } if path == "hello.txt"
    )));
    assert!(payloads.iter().any(|p| matches!(
        p,
        StepPayload::Error { code: Some(code), .. } if code == "unparsable_line"
    )));
    assert!(payloads.iter().any(|p| matches!(
        p,
        StepPayload::Usage { tokens, .. } if tokens.input_uncached == 1500 && tokens.cache_read == 500 && tokens.output == 80
    )));
    let totals = seen
        .iter()
        .filter(|e| matches!(e, SessionEvent::UsageTotals(_)))
        .count();
    assert_eq!(totals, 2);
    assert!(seen.iter().any(|e| matches!(
        e,
        SessionEvent::Verdict(VerdictOutcome::Reported(report)) if report.summary == "all good"
    )));
    assert!(matches!(
        seen.last(),
        Some(SessionEvent::TurnEnded(TurnEnd {
            status: TurnStatus::Completed,
            ..
        }))
    ));

    // Every step from Codex points at its line in the raw archive.
    let archive = read_archive(&attempt.job_dir.raw_archive())?;
    for event in &seen {
        if let SessionEvent::Step(step) = event
            && let Some(span) = step.source
        {
            assert!(archive.iter().any(|entry| entry.span == span), "{step:?}");
        }
    }

    // What colonyctl sent: the S1 command line, the environment, the requests.
    let (start, received) = attempt.log()?;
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
    assert!(argv.contains(&r#"mcp_servers.mobile.default_tools_approval_mode="approve""#));
    assert!(argv.contains(&"mcp_servers.node_repl.enabled=false"));
    assert!(argv.contains(&r#"shell_environment_policy.exclude=["MOBILE_TOKEN"]"#));
    assert!(!argv.iter().any(|a| a.contains(SECRET)));
    assert_eq!(start["env"]["COLONYCTL_JOB_ID"], "7");
    assert_eq!(
        start["env"]["COLONYCTL_ATTEMPT"].as_str(),
        Some(format!("{}-3", test_instance(&attempt.dir)).as_str())
    );
    assert_eq!(start["env"]["MOBILE_TOKEN"], SECRET);
    assert_eq!(
        start["env"]["CODEX_HOME"],
        json!(attempt.codex_home().to_string_lossy())
    );
    assert_eq!(
        methods(&received),
        [
            "initialize",
            "initialized",
            "skills/extraRoots/set",
            "thread/start",
            // Lists the user's `node_repl`, switched off: the configuration confirms it.
            "mcpServerStatus/list",
            "config/read",
            "account/read",
            "turn/start"
        ]
    );
    // From the job's working directory, as the thread runs.
    assert_eq!(received[5]["params"]["cwd"], received[3]["params"]["cwd"]);
    let thread_start = &received[3]["params"];
    assert_eq!(thread_start["approvalPolicy"], "never");
    assert_eq!(thread_start["sandbox"], "workspace-write");
    assert_eq!(thread_start["model"], "gpt-test");
    assert_eq!(thread_start["developerInstructions"], "Test the thing.");
    let turn_start = &received[7]["params"];
    assert_eq!(turn_start["threadId"], "thr_fake");
    assert_eq!(turn_start["effort"], "low");
    assert_eq!(turn_start["input"][0]["text"], "Check the build.");
    assert_eq!(turn_start["outputSchema"]["type"], "object");

    let session_ref = session.session_ref();
    let artifacts = attempt.runtime.collect(&session_ref).await?;
    assert_eq!(artifacts.len(), 1);
    assert_eq!(artifacts[0].kind, ArtifactKind::Transcript);
    // The rollout's records add up to the last protocol totals, one per response that
    // the totals count (the background request is in the telemetry only).
    let rollout = std::fs::read(&artifacts[0].path)?;
    let usage = attempt
        .runtime
        .transcript_usage(&session_ref, &artifacts[0], &rollout)
        .ok_or("no transcript usage")?;
    assert_eq!(usage.unreadable, 0, "{:?}", usage.problem);
    assert_eq!(usage.records.len(), 2);
    let sum = usage
        .records
        .iter()
        .fold(TokenCounts::default(), |sum, r| sum + r.tokens);
    let last_totals = seen
        .iter()
        .rev()
        .find_map(|e| match e {
            SessionEvent::UsageTotals(totals) => Some(totals.tokens),
            _ => None,
        })
        .ok_or("no totals")?;
    assert_eq!(sum, last_totals);
    assert!(usage.records.iter().all(|r| {
        r.request_id.starts_with("resp_")
            && r.session_id
                .as_ref()
                .is_some_and(|s| s.as_str() == "thr_fake")
    }));

    let started = Instant::now();
    let exit = session.dispose(Duration::from_secs(10)).await?;
    assert_eq!(exit.exit.end, ProcessEnd::Exited);
    assert_eq!(exit.exit.code, Some(0));
    assert!(started.elapsed() < Duration::from_secs(10));
    Ok(())
}

#[tokio::test]
async fn a_failing_command() -> TestResult {
    let attempt = Attempt::new("failing-command", definition())?;
    let (mut session, mut events, _) = attempt.start().await?;
    session.send("Run the tests.").await?;
    let seen = events_until(&mut events, turn_ended).await?;
    assert!(steps(&seen).iter().any(|p| matches!(
        p,
        StepPayload::ToolResult {
            status: ToolStatus::Failed,
            exit_code: Some(2),
            ..
        }
    )));
    assert!(seen.iter().any(|e| matches!(
        e,
        SessionEvent::Verdict(VerdictOutcome::Reported(report))
            if report.verdict == colonyctl_protocol::domain::Verdict::Failed
    )));
    session.dispose(Duration::from_secs(10)).await?;
    Ok(())
}

#[tokio::test]
async fn approvals_are_answered_from_the_definition_without_waiting() -> TestResult {
    let mut definition = definition();
    definition.verdict = VerdictMode::Off;
    let attempt = Attempt::new("approval", definition)?;
    let (mut session, mut events, _) = attempt.start().await?;
    session.send("Do it.").await?;
    let seen = events_until(&mut events, turn_ended).await?;

    // workspace-write: the command outside the sandbox and the new writable root are
    // declined, the file inside the working directory is accepted, the question gets no
    // answer and the unknown request an error.
    let (_, received) = attempt.log()?;
    let answer = |id: &str| {
        received
            .iter()
            .find(|m| m["id"] == id && m.get("method").is_none())
            .cloned()
            .unwrap_or(Value::Null)
    };
    assert_eq!(answer("srv-0")["result"], json!({ "decision": "decline" }));
    assert_eq!(answer("srv-1")["result"], json!({ "decision": "accept" }));
    assert_eq!(answer("srv-2")["result"], json!({ "decision": "decline" }));
    assert_eq!(answer("srv-3")["result"], json!({ "answers": {} }));
    assert_eq!(answer("srv-4")["error"]["code"], -32601);

    assert_eq!(lifecycle_texts(&seen, lifecycle::APPROVAL_GRANTED).len(), 1);
    let denied = lifecycle_texts(&seen, lifecycle::APPROVAL_DENIED);
    assert_eq!(denied.len(), 4);
    assert!(denied[0].contains("curl https://example.test"));
    assert!(seen.iter().any(|e| matches!(
        e,
        SessionEvent::TurnEnded(TurnEnd {
            status: TurnStatus::Completed,
            ..
        })
    )));
    session.dispose(Duration::from_secs(10)).await?;
    Ok(())
}

#[tokio::test]
async fn interrupt_ends_a_running_turn() -> TestResult {
    let attempt = Attempt::new("until-interrupted", definition())?;
    let (mut session, mut events, _) = attempt.start().await?;
    session.send("Wait forever.").await?;
    events_until(&mut events, |e| {
        matches!(e, SessionEvent::Step(step) if matches!(step.payload, StepPayload::ToolCall { .. }))
    })
    .await?;
    session.interrupt().await?;
    let seen = events_until(&mut events, turn_ended).await?;
    assert!(!lifecycle_texts(&seen, lifecycle::INTERRUPT_SENT).is_empty());
    assert!(matches!(
        seen.last(),
        Some(SessionEvent::TurnEnded(TurnEnd {
            status: TurnStatus::Interrupted,
            ..
        }))
    ));
    let (_, received) = attempt.log()?;
    let interrupt = received
        .iter()
        .find(|m| m["method"] == "turn/interrupt")
        .ok_or("no turn/interrupt")?;
    assert_eq!(
        interrupt["params"],
        json!({ "threadId": "thr_fake", "turnId": "turn_1" })
    );
    // Nothing left to interrupt.
    session.interrupt().await?;

    let exit = session.dispose(Duration::from_secs(10)).await?;
    assert_eq!(exit.exit.end, ProcessEnd::Interrupted);
    Ok(())
}

#[tokio::test]
async fn an_extra_active_mcp_server_refuses_the_job() -> TestResult {
    let attempt = Attempt::new("extra-mcp", definition())?;
    match attempt.start().await {
        Err(RuntimeError::IsolationFailed { active }) => assert_eq!(active, ["github"]),
        Err(e) => return Err(format!("expected IsolationFailed, got {e}").into()),
        Ok(_) => return Err("the job was not refused".into()),
    }
    let (_, received) = attempt.log()?;
    assert!(!methods(&received).contains(&"turn/start"));
    Ok(())
}

/// An agent with `user_plugins` runs with the user's own servers and those of their
/// plugins, which the session reports; without it the same Codex refuses the job
/// (`an_extra_active_mcp_server_refuses_the_job`).
#[tokio::test]
async fn an_agent_with_user_plugins_keeps_the_users_servers() -> TestResult {
    let mut definition = definition();
    definition.permissions = Permissions::FullAccess;
    definition.user_plugins = true;
    // `node_repl` is in the user's configuration, `github` comes from a plugin.
    let attempt = Attempt::new("extra-mcp", definition)?;
    let (session, mut events, _) = attempt.start().await?;
    let seen = events_until(&mut events, |e| matches!(e, SessionEvent::SessionInfo(_))).await?;
    let Some(SessionEvent::SessionInfo(details)) = seen.last() else {
        panic!("no SessionInfo");
    };
    let active = details.active_mcp.as_ref().ok_or("no active servers")?;
    assert_eq!(
        active.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(),
        ["github", "mobile", "node_repl"]
    );
    session.dispose(Duration::from_secs(10)).await?;
    let (start, _) = attempt.log()?;
    let argv: Vec<&str> = start["argv"]
        .as_array()
        .ok_or("no argv")?
        .iter()
        .filter_map(Value::as_str)
        .collect();
    for expected in [
        "features.plugins=true",
        "features.computer_use=true",
        "features.apps=false",
        "apps._default.enabled=false",
    ] {
        assert!(argv.contains(&expected), "{expected}: {argv:?}");
    }
    assert!(!argv.iter().any(|a| a.starts_with("mcp_servers.node_repl")));
    assert!(!argv.iter().any(|a| a.starts_with("plugins.")));
    Ok(())
}

/// ChatGPT apps include payments: no job runs with them, whatever its agent sets.
#[tokio::test]
async fn active_chatgpt_apps_refuse_every_job() -> TestResult {
    for user_plugins in [false, true] {
        let mut definition = definition();
        definition.permissions = Permissions::FullAccess;
        definition.user_plugins = user_plugins;
        let attempt = Attempt::new("chatgpt-apps", definition)?;
        match attempt.start().await {
            Err(RuntimeError::IsolationFailed { active }) => assert_eq!(active, ["codex_apps"]),
            Err(e) => return Err(format!("expected IsolationFailed, got {e}").into()),
            Ok(_) => return Err("the job was not refused".into()),
        }
        let (_, received) = attempt.log()?;
        assert!(!methods(&received).contains(&"turn/start"));
    }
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
    assert_eq!(exit.end, ProcessEnd::Exited);
    let exited = lifecycle_texts(&seen, lifecycle::PROCESS_EXITED);
    assert!(exited[0].contains("during a turn"), "{exited:?}");
    assert!(exited[0].contains("crashing"), "{exited:?}");
    assert!(!seen.iter().any(turn_ended));
    // The session can still be disposed, and a new turn fails at once.
    assert!(matches!(
        session.send("again").await,
        Err(RuntimeError::SessionEnded)
    ));
    let started = Instant::now();
    session.dispose(Duration::from_secs(10)).await?;
    assert!(started.elapsed() < Duration::from_secs(5));
    Ok(())
}

/// The grandchild fake-codex left behind, once it wrote its pid and start time.
async fn grandchild(attempt: &Attempt) -> TestResult<ProcessIdentity> {
    let codex_home = attempt.codex_home().to_path_buf();
    eventually(WAIT, || {
        let codex_home = codex_home.clone();
        async move { grandchild_process(&codex_home) }
    })
    .await
}

/// Waits briefly until `process` is gone: Windows reports a Job Object empty a moment
/// before its terminated processes are signaled.
async fn gone(process: ProcessIdentity) -> TestResult {
    eventually(Duration::from_secs(2), || async {
        (!process.is_running()).then_some(())
    })
    .await
    .map_err(|e| format!("process {} still runs: {e}", process.pid).into())
}

/// Leaves a grandchild in `attempt`'s scenario; it holds fake-codex's output open.
fn with_grandchild(attempt: &Attempt, scenario: &str) -> TestResult {
    std::fs::write(
        attempt.codex_home().join("fake-codex.json"),
        json!({"scenario": scenario, "grandchild": true}).to_string(),
    )?;
    Ok(())
}

/// A crash is reported with its exit code although a process Codex started still holds
/// its output open (on Windows every child inherits it).
#[tokio::test]
async fn a_crash_is_reported_while_a_grandchild_holds_the_output() -> TestResult {
    let mut definition = definition();
    definition.mcp.clear();
    let attempt = Attempt::new("crash", definition)?;
    with_grandchild(&attempt, "crash")?;
    let (mut session, mut events, _) = attempt.start().await?;
    let grandchild = grandchild(&attempt).await?;
    let started = Instant::now();
    session.send("Build it.").await?;
    let seen = events_until(&mut events, |e| matches!(e, SessionEvent::Exited { .. })).await?;
    assert!(started.elapsed() < Duration::from_secs(10));
    let Some(SessionEvent::Exited { exit }) = seen.last() else {
        panic!("no exit");
    };
    assert_eq!(exit.code, Some(3));
    assert!(grandchild.is_running());
    session.dispose(Duration::from_secs(10)).await?;
    gone(grandchild).await?;
    Ok(())
}

/// When Codex exits once its input closes, dispose ends what it left running at once
/// instead of waiting out the grace period, and reports a normal exit.
#[tokio::test]
async fn dispose_ends_a_left_behind_grandchild_once_codex_exits() -> TestResult {
    let mut definition = definition();
    definition.mcp.clear();
    let attempt = Attempt::new("success", definition)?;
    with_grandchild(&attempt, "success")?;
    let (mut session, mut events, _) = attempt.start().await?;
    session.send("Go.").await?;
    events_until(&mut events, turn_ended).await?;
    let grandchild = grandchild(&attempt).await?;

    let started = Instant::now();
    let exit = session.dispose(Duration::from_secs(10)).await?;
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "{:?}",
        started.elapsed()
    );
    assert_eq!(exit.exit.end, ProcessEnd::Exited);
    gone(grandchild).await?;
    let rest = drain(&mut events).await;
    let killed = lifecycle_texts(&rest, lifecycle::PROCESS_TREE_KILLED);
    assert_eq!(killed.len(), 1, "{killed:?}");
    assert!(killed[0].contains("left running"), "{killed:?}");
    Ok(())
}

/// A Codex that never answers `turn/interrupt` and ignores its input closing does not
/// hold up a stop: interrupt returns at once and dispose ends the tree after its grace.
#[tokio::test]
async fn a_hanging_codex_is_ended_within_the_grace_period() -> TestResult {
    let mut definition = definition();
    definition.mcp.clear();
    let attempt = Attempt::new("hang", definition)?;
    let (mut session, mut events, _) = attempt.start().await?;
    session.send("Go.").await?;
    events_until(&mut events, |e| {
        matches!(e, SessionEvent::Step(step) if matches!(step.payload, StepPayload::ToolCall { .. }))
    })
    .await?;
    let started = Instant::now();
    session.interrupt().await?;
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "{:?}",
        started.elapsed()
    );
    let grace = Duration::from_millis(500);
    let exit = session.dispose(grace).await?;
    let (_, received) = attempt.log()?;
    assert_eq!(
        exit.exit.end,
        ProcessEnd::Killed,
        "{:?}; fake-codex received {:?}",
        exit.exit,
        methods(&received)
    );
    assert!(started.elapsed() < grace + Duration::from_secs(10));
    assert!(methods(&received).contains(&"turn/interrupt"));
    Ok(())
}

/// Extra writable roots and network access in the user's `sandbox_workspace_write` do
/// not reach a `workspace-write` job: colonyctl pins the table, and Codex reports the
/// sandbox it applies, which is checked.
#[tokio::test]
async fn the_users_sandbox_settings_do_not_widen_a_job() -> TestResult {
    let mut definition = definition();
    definition.mcp.clear();
    let attempt = Attempt::new("success", definition)?;
    let outside = attempt.dir.path().to_string_lossy().replace('\\', "/");
    std::fs::write(
        attempt.codex_home().join("config.toml"),
        format!(
            "[sandbox_workspace_write]\nwritable_roots = [\"{outside}\"]\nnetwork_access = true\n"
        ),
    )?;
    let (mut session, mut events, plan) = attempt.start().await?;
    assert!(
        plan.args
            .iter()
            .any(|a| a == "sandbox_workspace_write.writable_roots=[]")
    );
    assert!(
        plan.args
            .iter()
            .any(|a| a == "sandbox_workspace_write.network_access=false")
    );
    session.send("Go.").await?;
    events_until(&mut events, turn_ended).await?;
    session.dispose(Duration::from_secs(10)).await?;
    Ok(())
}

/// MCP servers are switched off as Codex's effective configuration has them: also those
/// of a project layer above the working directory (up to the repository root).
#[tokio::test]
async fn servers_of_a_parent_project_layer_are_switched_off() -> TestResult {
    let mut definition = definition();
    definition.mcp.clear();
    let mut attempt = Attempt::new("success", definition)?;
    let repo = attempt.dir.path().join("work").join("repo");
    let sub = repo.join("sub");
    std::fs::create_dir_all(repo.join(".git"))?;
    std::fs::create_dir_all(repo.join(".codex"))?;
    std::fs::create_dir_all(&sub)?;
    std::fs::write(
        repo.join(".codex").join("config.toml"),
        "[mcp_servers.repo_tool]\ncommand = \"repo-tool\"\n",
    )?;
    attempt.spec.working_dir = sub;
    let (mut session, mut events, plan) = attempt.start().await?;
    assert!(
        plan.args
            .iter()
            .any(|a| a == "mcp_servers.repo_tool.enabled=false"),
        "{:?}",
        plan.args
    );
    session.send("Go.").await?;
    events_until(&mut events, turn_ended).await?;
    session.dispose(Duration::from_secs(10)).await?;
    Ok(())
}

/// A project layer Codex does not load (an untrusted project) gets no switches: switching
/// off a server Codex does not know would stop it from starting.
#[tokio::test]
async fn servers_of_a_layer_codex_does_not_load_are_left_alone() -> TestResult {
    let mut definition = definition();
    definition.mcp.clear();
    let attempt = Attempt::new("success", definition)?;
    std::fs::write(
        attempt.codex_home().join("fake-codex.json"),
        json!({"scenario": "success", "untrustedProject": true}).to_string(),
    )?;
    let work = attempt.dir.path().join("work");
    std::fs::create_dir_all(work.join(".codex"))?;
    std::fs::write(
        work.join(".codex").join("config.toml"),
        "[mcp_servers.proj_tool]\ncommand = \"proj-tool\"\n",
    )?;
    let (mut session, mut events, plan) = attempt.start().await?;
    assert!(
        !plan.args.iter().any(|a| a.contains("proj_tool")),
        "{:?}",
        plan.args
    );
    assert!(
        plan.args
            .iter()
            .any(|a| a == "mcp_servers.node_repl.enabled=false")
    );
    session.send("Go.").await?;
    events_until(&mut events, turn_ended).await?;
    session.dispose(Duration::from_secs(10)).await?;
    Ok(())
}

#[tokio::test]
async fn a_configuration_error_fails_the_start_at_once() -> TestResult {
    let attempt = Attempt::new("config-error", definition())?;
    let started = Instant::now();
    match attempt.start().await {
        Err(RuntimeError::Agent(message)) => {
            assert!(message.contains("Error loading config.toml"), "{message}");
        }
        Err(e) => return Err(format!("expected an agent error, got {e}").into()),
        Ok(_) => return Err("the start did not fail".into()),
    }
    assert!(started.elapsed() < Duration::from_secs(10));
    Ok(())
}

#[tokio::test]
async fn dispose_ends_the_whole_tree_within_its_grace_period() -> TestResult {
    let mut definition = definition();
    definition.mcp.clear();
    let attempt = Attempt::new("ignore-stdin", definition)?;
    let (mut session, mut events, _) = attempt.start().await?;
    session.send("Go.").await?;
    events_until(&mut events, turn_ended).await?;

    let grandchild = grandchild(&attempt).await?;
    assert!(grandchild.is_running());

    let grace = Duration::from_millis(500);
    let started = Instant::now();
    let exit = session.dispose(grace).await?;
    assert_eq!(exit.exit.end, ProcessEnd::Killed);
    assert!(started.elapsed() >= grace);
    assert!(started.elapsed() < grace + Duration::from_secs(10));
    // dispose returns once the tree is gone, grandchild included.
    assert!(!grandchild.is_running());

    let rest = drain(&mut events).await;
    assert_eq!(
        lifecycle_texts(&rest, lifecycle::PROCESS_TREE_KILLED).len(),
        1
    );
    assert!(
        !rest
            .iter()
            .any(|e| matches!(e, SessionEvent::Exited { .. }))
    );
    Ok(())
}

async fn drain(receiver: &mut Receiver<SessionEvent>) -> Vec<SessionEvent> {
    let mut rest = Vec::new();
    while let Ok(event) = receiver.try_recv() {
        rest.push(event);
    }
    rest
}

#[tokio::test]
async fn prepare_refuses_what_cannot_run() -> TestResult {
    let attempt = Attempt::new("success", definition())?;
    let missing = CodexRuntime::new(
        CodexOptions::new()
            .with_executable(attempt.dir.path().join("no-codex.exe"))
            .with_interactive_session(true),
    );
    let error = missing
        .prepare(&attempt.spec, &attempt.job_dir)
        .await
        .err()
        .ok_or("prepare succeeded without Codex")?;
    assert!(matches!(error, RuntimeError::NotInstalled { .. }));
    assert!(error.reject_reason().is_some());

    let mut with_skill = definition();
    with_skill.skills = vec![colonyctl_protocol::domain::SkillRef {
        name: "kit".into(),
        sha256: colonyctl_protocol::Sha256Digest::of(b"kit"),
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
    let plan = attempt
        .runtime
        .prepare(&attempt.spec, &attempt.job_dir)
        .await?;
    assert_eq!(plan.program, fake_codex!());
    assert!(Path::new(&plan.cwd).is_dir());
    Ok(())
}

/// In Windows session 0 Codex's sandboxed commands time out (spike S1): `detect` warns,
/// and `prepare` refuses `read-only` and `workspace-write` jobs before it starts anything,
/// with a reason that keeps the hub from offering the job to this node again. A
/// `full-access` job runs without the sandbox and is prepared.
#[tokio::test]
async fn outside_the_desktop_session_sandboxed_jobs_are_refused() -> TestResult {
    let mut attempt = Attempt::new("success", definition())?;
    attempt.runtime = CodexRuntime::new(
        fake_codex_options(&fake_codex!(), &attempt.codex_home()).with_interactive_session(false),
    );
    let info = attempt.runtime.detect().await;
    assert!(info.installed, "{info:?}");
    assert!(
        info.warnings
            .iter()
            .any(|w| w.contains("session 0") && w.contains("desktop session")),
        "{:?}",
        info.warnings
    );
    // The warning reaches the hub with the runtime (`node_info`).
    assert_eq!(info.to_wire().warnings, info.warnings);
    let started = |attempt: &Attempt| {
        std::fs::read_to_string(attempt.codex_home().join(FAKE_CODEX_LOG_FILE_NAME))
            .unwrap_or_default()
            .lines()
            .filter(|l| l.contains("\"argv\""))
            .count()
    };
    let before = started(&attempt);

    for permissions in [Permissions::ReadOnly, Permissions::WorkspaceWrite] {
        let mut definition = definition();
        definition.permissions = permissions;
        attempt.spec.agent = AgentDefSnapshot::new(AgentName::new("tester"), false, definition)?;
        let error = attempt
            .runtime
            .prepare(&attempt.spec, &attempt.job_dir)
            .await
            .err()
            .ok_or("prepared a sandboxed job in session 0")?;
        assert!(
            matches!(error, RuntimeError::Unavailable { .. }),
            "{error:?}"
        );
        assert_eq!(
            error.reject_reason(),
            Some(colonyctl_protocol::node::RejectReason::RuntimeUnavailable)
        );
        let text = error.to_string();
        assert!(
            text.contains("session 0") && text.contains("desktop session"),
            "{text}"
        );
    }
    assert_eq!(started(&attempt), before, "nothing was started");

    let mut definition = definition();
    definition.permissions = Permissions::FullAccess;
    attempt.spec.agent = AgentDefSnapshot::new(AgentName::new("tester"), false, definition)?;
    let plan = attempt
        .runtime
        .prepare(&attempt.spec, &attempt.job_dir)
        .await?;
    assert_eq!(plan.session["sandbox"], "danger-full-access");
    Ok(())
}
