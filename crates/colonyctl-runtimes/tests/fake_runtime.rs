//! A runtime written against the public interface only, driven the way the node drives
//! runtimes: registry lookup, prepare, write the plan, resolve secrets, start, send,
//! consume events, dispose.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use colonyctl_platform::AttemptMarker;
use colonyctl_protocol::domain::{
    AgentDefSnapshot, Permissions, ResolvedAgentDef, SnapshotMcpServer, SnapshotRequirements,
    VerdictMode, WorkspaceSpec,
};
use colonyctl_protocol::ids::{AgentName, AttemptNo, JobId, LeaseEpoch, SessionId, TaskId};
use colonyctl_protocol::node::{ExitInfo, NoticeLevel, ProcessEnd, StartJob};
use colonyctl_protocol::steps::StepPayload;
use colonyctl_runtimes::archive::read_archive;
use colonyctl_runtimes::io::VerdictOutcome;
use colonyctl_runtimes::{
    AgentRequest, AgentSession, ApprovalPolicy, Artifact, Decision, Direction, EnvValue, EventSink,
    JobDir, JobSpec, LaunchPlan, LoginState, PlannedFile, QuotaSnapshot, RawArchive, RawHeader,
    Redactor, Runtime, RuntimeError, RuntimeId, RuntimeInfo, RuntimeRegistry, SessionEvent,
    SessionExit, SessionIo, SessionRef, TurnEnd, TurnStatus,
};

struct FakeRuntime;

struct FakeSession {
    session: SessionRef,
    io: SessionIo,
}

#[async_trait]
impl Runtime for FakeRuntime {
    fn id(&self) -> RuntimeId {
        RuntimeId::Codex
    }

    async fn detect(&self) -> RuntimeInfo {
        RuntimeInfo {
            login: LoginState::LoggedIn,
            installed: true,
            version: Some("0.0.1".into()),
            ..RuntimeInfo::not_installed(self.id())
        }
    }

    async fn quota(&self) -> Option<QuotaSnapshot> {
        None
    }

    async fn prepare(&self, job: &JobSpec, dir: &JobDir) -> Result<LaunchPlan, RuntimeError> {
        if job.definition().effort.is_some() {
            return Err(RuntimeError::UnsupportedOption {
                runtime: self.id(),
                option: "effort".into(),
                detail: "the fake runtime has no effort setting".into(),
            });
        }
        let env: BTreeMap<String, EnvValue> = job.base_env().into_iter().collect();
        let mcp_env = job
            .definition()
            .mcp
            .iter()
            .map(|(server, def)| {
                let vars = def
                    .env
                    .iter()
                    .map(|(name, value)| (name.clone(), EnvValue::from_definition(value)))
                    .collect();
                (server.clone(), vars)
            })
            .collect();
        Ok(LaunchPlan {
            runtime: self.id(),
            program: PathBuf::from("fake-agent"),
            args: vec!["serve".into()],
            env,
            mcp_env,
            env_remove: vec!["OPENAI_API_KEY".into()],
            cwd: job.working_dir.clone(),
            files: vec![PlannedFile {
                path: "config/settings.json".into(),
                contents: "{}".into(),
                private: false,
            }],
            copies: vec![],
            session: serde_json::json!({
                "jobDir": dir.path(),
                "job": job.job,
                "attempt": job.attempt,
            }),
        })
    }

    async fn start(
        &self,
        plan: LaunchPlan,
        io: SessionIo,
    ) -> Result<Box<dyn AgentSession>, RuntimeError> {
        // A real runtime spawns `plan.command()?` here; the fake only checks it builds.
        plan.command()?;
        let session_id = SessionId::new("thread-1");
        let job_dir: PathBuf = serde_json::from_value(plan.session["jobDir"].clone())
            .map_err(|e| RuntimeError::InvalidPlan(e.to_string()))?;
        io.events
            .emit(SessionEvent::SessionStarted {
                session_id: session_id.clone(),
                runtime_version: Some("0.0.1".into()),
                transcript: None,
            })
            .await?;
        Ok(Box::new(FakeSession {
            session: SessionRef {
                runtime: plan.runtime,
                job: JobId::new(41),
                attempt: AttemptNo::FIRST,
                lease_epoch: LeaseEpoch::new(3),
                session_id,
                job_dir,
                working_dir: plan.cwd,
                transcript: None,
                runtime_version: Some("0.0.1".into()),
            },
            io,
        }))
    }

    async fn resume(
        &self,
        plan: LaunchPlan,
        previous: &SessionRef,
        io: SessionIo,
    ) -> Result<Box<dyn AgentSession>, RuntimeError> {
        // A new attempt that continues the previous attempt's session.
        plan.command()?;
        Ok(Box::new(FakeSession {
            session: SessionRef {
                lease_epoch: LeaseEpoch::new(previous.lease_epoch.get() + 1),
                ..previous.clone()
            },
            io,
        }))
    }

    async fn collect(&self, _session: &SessionRef) -> Result<Vec<Artifact>, RuntimeError> {
        Ok(Vec::new())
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
        let request = serde_json::json!({"method": "turn/start", "prompt": prompt});
        self.io
            .archive
            .append(Direction::Sent, request.to_string().as_bytes())?;
        let reply =
            br#"{"method":"item/completed","text":"{\"verdict\":\"passed\",\"summary\":\"ok\"}"}"#;
        let span = self.io.archive.append(Direction::Recv, reply)?;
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
            .notice(NoticeLevel::Info, "interrupt", "nothing to interrupt")
            .await
    }

    async fn on_request(&mut self, request: AgentRequest) -> Result<Decision, RuntimeError> {
        Ok(self.io.approvals.decide(&request))
    }

    async fn dispose(self: Box<Self>, _grace: Duration) -> Result<SessionExit, RuntimeError> {
        self.io.archive.sync()?;
        Ok(SessionExit {
            exit: ExitInfo {
                code: Some(0),
                signal: None,
                end: ProcessEnd::Exited,
            },
        })
    }
}

fn start_job(working_dir: &str) -> StartJob {
    let definition = ResolvedAgentDef {
        runtime: RuntimeId::Codex,
        model: None,
        effort: None,
        instructions: Some("Test the login page.".into()),
        skills: vec![],
        mcp: BTreeMap::from([(
            "mobile".to_owned(),
            SnapshotMcpServer {
                command: Some("mobile-mcp".into()),
                env: BTreeMap::from([("TOKEN".into(), "${node:MOBILE_TOKEN}".into())]),
                ..SnapshotMcpServer::default()
            },
        )]),
        permissions: Permissions::WorkspaceWrite,
        requires: SnapshotRequirements::default(),
        verdict: VerdictMode::Structured,
        user_plugins: false,
    };
    let agent = AgentDefSnapshot::new(AgentName::new("android-tester"), false, definition)
        .unwrap_or_else(|e| panic!("{e}"));
    StartJob {
        job: JobId::new(41),
        task: TaskId::new("cli:1"),
        attempt: AttemptNo::FIRST,
        lease_epoch: LeaseEpoch::new(3),
        job_key: None,
        agent,
        workspace: WorkspaceSpec::Directory {
            path: working_dir.to_owned(),
        },
        prompt: "Check the login page.".into(),
        bundles: vec![],
        resources: vec![],
        timeout_s: Some(600),
    }
}

#[tokio::test]
async fn node_drives_a_runtime_through_the_interface() {
    let data = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
    let work = data.path().join("work");
    std::fs::create_dir_all(&work).unwrap_or_else(|e| panic!("{e}"));

    let mut registry = RuntimeRegistry::new();
    assert!(registry.register(Arc::new(FakeRuntime)).is_none());
    let runtime = registry
        .require(&RuntimeId::Codex)
        .unwrap_or_else(|e| panic!("{e}"));
    assert!(registry.require(&RuntimeId::ClaudeCode).is_err());
    assert!(registry.detect_all().await[0].is_usable());
    // A runtime that does not say otherwise can do none of the optional things.
    assert_eq!(
        runtime.capabilities(),
        colonyctl_protocol::node::RuntimeCapabilities::default()
    );

    let command = start_job(&work.to_string_lossy());
    let spec = JobSpec::from_start_job(
        &command,
        work.clone(),
        None,
        AttemptMarker::new("node-instance", command.lease_epoch.get()),
    );
    assert_eq!(spec.timeout, Some(Duration::from_secs(600)));
    assert!(
        spec.base_env()
            .iter()
            .any(|(name, _)| name == colonyctl_platform::ATTEMPT_MARKER_ENV_VAR)
    );
    let dir = JobDir::for_attempt(data.path(), spec.job, spec.attempt, spec.lease_epoch);
    dir.create().unwrap_or_else(|e| panic!("{e}"));

    let plan = runtime
        .prepare(&spec, &dir)
        .await
        .unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(
        plan.secret_names().ok(),
        Some(vec!["MOBILE_TOKEN".to_owned()])
    );
    dir.write_plan(&plan).unwrap_or_else(|e| panic!("{e}"));
    assert!(dir.config_dir().join("settings.json").is_file());
    assert_eq!(dir.read_plan().ok().as_ref(), Some(&plan));

    let redactor = Redactor::default();
    let secrets = |name: &str| (name == "MOBILE_TOKEN").then(|| "mobile-token-value".to_owned());
    let resolved = plan
        .resolve_secrets(&secrets, &redactor)
        .unwrap_or_else(|e| panic!("{e}"));

    let archive = RawArchive::create(
        &dir.raw_archive(),
        &RawHeader::new(spec.job, spec.attempt, spec.lease_epoch, RuntimeId::Codex),
        redactor.clone(),
    )
    .unwrap_or_else(|e| panic!("{e}"));
    let (events, mut receiver) = EventSink::channel(64);
    let io = SessionIo {
        events,
        archive,
        approvals: ApprovalPolicy::for_job(&spec),
        redactor,
    };
    let mut session = runtime
        .start(resolved, io)
        .await
        .unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(session.session_id().as_str(), "thread-1");
    session
        .send(&spec.prompt)
        .await
        .unwrap_or_else(|e| panic!("{e}"));
    let decision = session
        .on_request(AgentRequest::McpToolCall {
            server: "payments".into(),
            tool: "pay".into(),
        })
        .await
        .unwrap_or_else(|e| panic!("{e}"));
    assert!(!decision.is_allowed());
    let exit = session
        .dispose(Duration::from_secs(1))
        .await
        .unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(exit.exit.code, Some(0));

    let mut seen = Vec::new();
    while let Ok(event) = receiver.try_recv() {
        seen.push(event);
    }
    assert!(matches!(seen[0], SessionEvent::SessionStarted { .. }));
    let SessionEvent::Step(step) = &seen[1] else {
        panic!("expected a step, got {:?}", seen[1]);
    };
    let span = step.source.unwrap_or_else(|| panic!("step without source"));
    assert!(
        read_archive(&dir.raw_archive())
            .unwrap_or_else(|e| panic!("{e}"))
            .iter()
            .any(|entry| entry.span == span)
    );
    assert!(matches!(
        &seen[2],
        SessionEvent::Verdict(VerdictOutcome::Reported(_))
    ));
    assert!(matches!(
        &seen[3],
        SessionEvent::TurnEnded(TurnEnd {
            status: TurnStatus::Completed,
            ..
        })
    ));
}
