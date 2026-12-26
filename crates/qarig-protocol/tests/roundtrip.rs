//! Serde round trips for every top-level message, unknown-event preservation, runtime id
//! parsing and wire spellings.

use std::collections::BTreeMap;
use std::fmt::Debug;

use qarig_protocol::api::{
    AddNodeRequest, AddNodeResponse, AgentView, ApiError, AttentionKind, AttentionView,
    BoardCounts, BoardEvent, BoardSnapshot, ContinueRequest, ContinuesView, DispatchRequest,
    DispatchResponse, ErrorDetail, ForgetNodeResponse, HubPause, JobActionResponse, JobList,
    JobUntrusted, JobUsage, JobUsageSource, JobView, ListJobsQuery, ListTasksQuery, MessageView,
    MissingRequirement, NodeActionRequest, NodeActionResponse, NodeView, QuestionView, QuotaState,
    QuotaView, Rejection, RequirementKind, ResourceView, RuntimeView, SendMessageRequest,
    StepKindList, StepList, StepView, StepsQuery, StopInfo, StopRequest, StorageWarning,
    StorageWarningKind, TaskCounts, TaskList, TaskView, TunnelState, TunnelView, WaitMode,
    WaitReason, WaitRequest, WaitResponse, WaitingFor, mcp,
};
use qarig_protocol::config::McpCommandRule;
use qarig_protocol::domain::{
    AgentDefSnapshot, Baseline, CheckOutcome, CheckSpec, CheckStatus, Dispatcher, DispatcherKind,
    Effort, JobFile, JobState, LocalChanges, LocalCode, MessageState, ModelInfo, Outcome,
    ParseRuntimeIdError, Permissions, Platform, Requirements, ResolvedAgentDef, RuntimeId,
    SkillRef, SnapshotMcpServer, SnapshotRequirements, Verdict, VerdictMode, VerdictReport,
    WorkspaceSpec,
};
use qarig_protocol::ids::{
    AgentName, ArtifactName, AttemptNo, BootId, CheckId, ClientRequestId, Generation, InstanceId,
    JobId, Label, LeaseEpoch, MessageId, NodeName, RepoName, ResourceName, Seq, SessionId,
    StreamId, TaskId, TurnId,
};
use qarig_protocol::node::auth::{
    AccountHmac, AccountHmacKey, AuthProof, BlobToken, NodeToken, Nonce, TokenId,
};
use qarig_protocol::node::blob::{
    BlobError, BlobErrorCode, BlobRef, BlobState, BlobStatus, BlobUploadQuery,
};
use qarig_protocol::node::{
    Ack, ActiveMcpServer, ArtifactEvent, ArtifactKind, AttemptPhase, Authenticate, Challenge,
    CheckEvidence, CheckResultEvent, CodeBundle, Collect, CollectItem, ContinueFrom, DroppedEvent,
    EventBatch, EventClass, EventEnvelope, ExitInfo, Heartbeat, Hello, HubFrame, JobAccepted,
    JobFinished, JobKey, JobMessage, JobRejected, JobStarted, KnownEvent, MessageResultEvent,
    NodeEvent, NodeFrame, NodeInfo, NodeSettings, NoticeEvent, NoticeLevel, OsInfo, OtelEvent,
    OtelRecord, OtelSignal, OutboxStats, PROTOCOL_VERSION, PauseReason, Probe, ProbeResult,
    ProcessEnd, ProcessIdentity, ProtocolVersion, QuestionAnsweredEvent, QuestionEvent,
    RateLimitEvent, RejectCode, RejectHandling, RejectReason, Rejected, RepoInfo, ResourceInfo,
    ResourceState, ResourceStatus, RunningAttempt, RuntimeCapabilities, RuntimeInfo,
    SessionInfoEvent, Software, StartJob, StepEvent, StopJob, StopReason, StreamPosition,
    TurnEndedEvent, TurnStatus, UsageEvent, UsageSummaryEvent, UsageTotalsEvent, Welcome,
    decode_frame, encode_frame, limits,
};
use qarig_protocol::steps::{
    FileChangeKind, PlanEntry, PlanEntryStatus, RawSpan, Step, StepKind, StepPayload, ToolKind,
    ToolStatus,
};
use qarig_protocol::usage::{
    BillingMode, CreditsSnapshot, CumulativeUsage, RateLimitSnapshot, RateLimitStatus, TokenCounts,
    UsageRecord, UsageSource,
};
use qarig_protocol::{Sha256Digest, Timestamp};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::json;

/// Serialises, parses and serialises again; both the value and the JSON must survive.
fn round_trip<T: Serialize + DeserializeOwned + PartialEq + Debug>(value: &T) -> serde_json::Value {
    let text = serde_json::to_string(value).unwrap_or_else(|e| panic!("serialise {value:?}: {e}"));
    let back: T = serde_json::from_str(&text).unwrap_or_else(|e| panic!("parse {text}: {e}"));
    assert_eq!(&back, value, "value changed in a round trip through {text}");
    let again = serde_json::to_string(&back).unwrap_or_default();
    assert_eq!(again, text, "JSON changed in a round trip");
    serde_json::from_str(&text).unwrap_or_default()
}

fn ts(text: &str) -> Timestamp {
    text.parse()
        .unwrap_or_else(|e| panic!("bad timestamp {text}: {e}"))
}

fn uuid<T: std::str::FromStr>(n: u8) -> T
where
    T::Err: Debug,
{
    format!("00000000-0000-4000-8000-0000000000{n:02x}")
        .parse()
        .unwrap_or_else(|e| panic!("{e:?}"))
}

fn tokens() -> TokenCounts {
    TokenCounts {
        input_uncached: 13_760,
        cache_read: 13_432,
        cache_write: 0,
        output: 137,
        reasoning: Some(64),
    }
}

fn rate_limit() -> RateLimitSnapshot {
    RateLimitSnapshot {
        runtime: RuntimeId::Codex,
        limit_id: "primary".into(),
        plan: Some("plus".into()),
        window_minutes: Some(300),
        used: None,
        limit: None,
        used_percent: Some(62.5),
        resets_at: Some(ts("2026-12-22T21:40:00Z")),
        observed_at: ts("2026-12-22T15:00:00Z"),
        status: Some(RateLimitStatus::AllowedWarning),
        credits: Some(CreditsSnapshot {
            has_credits: true,
            unlimited: false,
        }),
        spend_limit_reached: Some(false),
        main: Some(true),
    }
}

fn snapshot() -> AgentDefSnapshot {
    let definition = ResolvedAgentDef {
        runtime: RuntimeId::Codex,
        model: Some("gpt-6.2-sol".into()),
        effort: Some(Effort::new("medium")),
        instructions: Some("You test Android apps on a real phone.".into()),
        skills: vec![SkillRef {
            name: "api-test-kit".into(),
            sha256: Sha256Digest::of(b"bundle"),
            size: 4096,
        }],
        mcp: BTreeMap::from([(
            "mobile".to_owned(),
            SnapshotMcpServer {
                command: Some("mobile-mcp".into()),
                args: vec!["--serial".into(), "emulator-5554".into()],
                env: BTreeMap::from([("TOKEN".into(), "${node:MOBILE_TOKEN}".into())]),
                ..SnapshotMcpServer::default()
            },
        )]),
        permissions: Permissions::WorkspaceWrite,
        requires: SnapshotRequirements {
            resources: vec![ResourceName::new("phone")],
            platform: None,
            labels: vec![],
        },
        verdict: VerdictMode::Structured,
        user_plugins: false,
    };
    AgentDefSnapshot::new(AgentName::new("android-tester"), false, definition)
        .unwrap_or_else(|e| panic!("{e}"))
}

fn running_attempt() -> RunningAttempt {
    RunningAttempt {
        job: JobId::new(1042),
        attempt: AttemptNo::FIRST,
        lease_epoch: LeaseEpoch::new(3),
        job_key: Some(JobKey::from_bytes([0xab; 16])),
        phase: AttemptPhase::Running,
        process: Some(ProcessIdentity {
            pid: 4242,
            start_time: 134_000_000_000_000_000,
        }),
        session_id: Some(SessionId::new("thread-1")),
        stop_requested: false,
    }
}

fn resource_status() -> ResourceStatus {
    ResourceStatus {
        name: ResourceName::new("phone"),
        state: ResourceState::Held,
        held_by: Some(JobId::new(1042)),
        detail: Some("device".into()),
        locked: false,
        checked_at: ts("2026-12-22T15:00:01Z"),
    }
}

fn runtime_info() -> RuntimeInfo {
    RuntimeInfo {
        runtime: RuntimeId::Codex,
        installed: true,
        version: Some("0.179.0".into()),
        logged_in: Some(true),
        billing_mode: Some("subscription".into()),
        warnings: vec![],
        capabilities: Some(RuntimeCapabilities {
            skills: true,
            telemetry: false,
            structured_verdict: true,
        }),
        models: vec![ModelInfo {
            id: "gpt-6.2-sol".into(),
            efforts: vec![Effort::new("low"), Effort::new("medium")],
            default_effort: Some(Effort::new("low")),
        }],
        automatic_model: Some("gpt-6.2-sol".into()),
    }
}

fn node_info() -> NodeInfo {
    NodeInfo {
        software: Software {
            name: "qarig".into(),
            version: "0.1.0".into(),
        },
        os: OsInfo {
            platform: Some(Platform::Windows),
            name: "Windows 11".into(),
            version: "10.0.26100".into(),
            arch: "x86_64".into(),
        },
        interactive_session: Some(true),
        runtimes: vec![runtime_info()],
        resources: vec![ResourceInfo {
            name: ResourceName::new("phone"),
            description: Some("Android test phone".into()),
        }],
        labels: vec![Label::new("android")],
        max_parallel: 2,
        allowed_runtimes: vec![RuntimeId::Codex],
        max_permissions: Permissions::WorkspaceWrite,
        accepts_inline_definitions: false,
        mcp_commands: vec![
            "C:/tools/mobile-mcp.exe".into(),
            McpCommandRule::Prefix(vec!["npx".into(), "-y".into(), "some-mcp".into()]),
        ],
        mcp_urls: vec!["https://mcp.example.com/".into()],
        mcp_secrets: vec!["MOBILE_TOKEN".into()],
        workspace_roots: vec!["C:/work".into(), "C:/src/app".into()],
        repos: vec![RepoInfo {
            name: RepoName::new("app"),
        }],
        user_plugins: true,
        checks: true,
        continues: true,
        files: true,
        commands: true,
    }
}

fn step() -> Step {
    Step {
        attempt: AttemptNo::FIRST,
        seq: 7,
        node_time: ts("2026-12-22T15:01:00.250Z"),
        source: Some(RawSpan {
            offset: 10_240,
            length: 512,
        }),
        parser_version: "codex-app-server/1".into(),
        truncated: false,
        turn_id: Some(TurnId::new("turn-1")),
        parent_call_id: Some("call-0".into()),
        payload: StepPayload::ToolCall {
            call_id: "call-1".into(),
            tool_kind: ToolKind::Command,
            title: "pwsh scripts/bisect-coupon.ps1".into(),
            input: json!({ "command": ["pwsh", "scripts/bisect-coupon.ps1"] }),
            status: ToolStatus::InProgress,
            mcp_server: None,
        },
    }
}

fn every_step_payload() -> Vec<StepPayload> {
    vec![
        StepPayload::Thinking {
            text: "Checking the coupon path".into(),
        },
        StepPayload::Message {
            markdown: "**Found** the crash.".into(),
        },
        step().payload,
        StepPayload::ToolResult {
            call_id: "call-1".into(),
            status: ToolStatus::Completed,
            output: "ok".into(),
            exit_code: Some(0),
            duration_ms: Some(1_200),
        },
        StepPayload::FileChange {
            path: "src/coupon.rs".into(),
            change: FileChangeKind::Modified,
            previous_path: None,
            additions: Some(3),
            deletions: Some(1),
        },
        StepPayload::Plan {
            entries: vec![PlanEntry {
                content: "Reproduce".into(),
                status: PlanEntryStatus::InProgress,
            }],
        },
        StepPayload::Usage {
            tokens: tokens(),
            model: Some("gpt-6.2-sol".into()),
        },
        StepPayload::Error {
            message: "tool failed".into(),
            code: None,
        },
        StepPayload::Lifecycle {
            event: qarig_protocol::steps::lifecycle::TURN_STARTED.into(),
            text: None,
        },
    ]
}

fn every_known_event() -> Vec<KnownEvent> {
    let job = JobId::new(1042);
    let attempt = AttemptNo::FIRST;
    let lease_epoch = LeaseEpoch::new(3);
    vec![
        KnownEvent::JobAccepted(JobAccepted {
            job,
            attempt,
            lease_epoch,
        }),
        KnownEvent::JobRejected(JobRejected {
            job,
            attempt,
            lease_epoch,
            reason: RejectReason::ResourceBusy,
            detail: Some("phone in use".into()),
            truncated: false,
        }),
        KnownEvent::JobStarted(JobStarted {
            job,
            attempt,
            lease_epoch,
            session_id: Some(SessionId::new("thread-1")),
            process: ProcessIdentity {
                pid: 4242,
                start_time: 1,
            },
            runtime_version: Some("0.179.0".into()),
            working_directory: "C:/work/app".into(),
            transcript_path: Some("C:/Users/me/.codex/sessions/rollout-1.jsonl".into()),
            model: Some("gpt-6.2-sol".into()),
            quota_start: Some(vec![rate_limit()]),
            commit: Some("0123456789abcdef0123456789abcdef01234567".into()),
        }),
        KnownEvent::Step(StepEvent {
            job,
            lease_epoch,
            step: step(),
        }),
        KnownEvent::Usage(UsageEvent {
            job,
            attempt,
            lease_epoch,
            record: UsageRecord {
                source: UsageSource::CodexRollout,
                request_id: "resp_1".into(),
                session_id: Some(SessionId::new("thread-1")),
                turn_id: Some(TurnId::new("turn-1")),
                at: Some(ts("2026-12-22T15:01:00Z")),
                model_requested: Some("gpt-6.2-sol".into()),
                model_served: None,
                tokens: tokens(),
                raw_usage_json: json!({ "input_tokens": 27192, "cached_input_tokens": 13432 }),
                request_id_derived: false,
            },
        }),
        KnownEvent::UsageTotals(UsageTotalsEvent {
            job,
            attempt,
            lease_epoch,
            totals: CumulativeUsage {
                session_id: None,
                tokens: tokens(),
                raw_usage_json: json!({}),
            },
        }),
        KnownEvent::RateLimit(RateLimitEvent {
            job: Some(job),
            attempt: Some(attempt),
            lease_epoch: Some(lease_epoch),
            snapshot: rate_limit(),
        }),
        KnownEvent::Otel(otel()),
        KnownEvent::Artifact(ArtifactEvent {
            job,
            attempt,
            lease_epoch,
            artifact_kind: ArtifactKind::RawOutput,
            name: ArtifactName::new("protocol.ndjson"),
            blob: BlobRef {
                sha256: Sha256Digest::of(b"raw"),
                size: 123_456,
                media_type: Some("application/x-ndjson".into()),
            },
        }),
        KnownEvent::JobFinished(JobFinished {
            job,
            attempt,
            lease_epoch,
            outcome: Outcome::Completed,
            verdict: Some(VerdictReport {
                verdict: Verdict::Failed,
                summary: "Checkout crashes after applying a coupon".into(),
            }),
            exit: Some(ExitInfo {
                code: Some(0),
                signal: None,
                end: ProcessEnd::Exited,
            }),
            stop_requested: false,
            duration_ms: Some(878_000),
            error: None,
            tree_gone: true,
            truncated: false,
            quota_end: Some(vec![rate_limit()]),
            checks: vec![CheckOutcome {
                id: CheckId::new("A1"),
                status: CheckStatus::Failed,
                baseline: Some(Baseline::Passed),
            }],
        }),
        KnownEvent::CheckResult(CheckResultEvent {
            job,
            attempt,
            lease_epoch,
            report: 1,
            check: CheckId::new("A1"),
            title: None,
            status: CheckStatus::Failed,
            baseline: Some(Baseline::Passed),
            observation: "The sign-in page comes back".into(),
            evidence: vec![CheckEvidence {
                name: ArtifactName::new("a1.png"),
                description: "After reopening the tab".into(),
                blob: BlobRef {
                    sha256: Sha256Digest::of(b"png"),
                    size: 3,
                    media_type: Some("image/png".into()),
                },
            }],
            commit: Some("0123456789abcdef0123456789abcdef01234567".into()),
            changed_files: Some(false),
        }),
        KnownEvent::Question(QuestionEvent {
            job,
            attempt,
            lease_epoch,
            question: 1,
            text: "Which account?".into(),
            tried: Some("the default one".into()),
        }),
        KnownEvent::QuestionAnswered(QuestionAnsweredEvent {
            job,
            attempt,
            lease_epoch,
            question: 1,
            waited_ms: 61_000,
        }),
        KnownEvent::MessageResult(MessageResultEvent {
            job,
            attempt,
            lease_epoch,
            message: MessageId::from_uuid(uuid::Uuid::from_u128(7)),
            state: MessageState::Failed,
            detail: Some("the turn had just ended".into()),
        }),
        KnownEvent::Notice(NoticeEvent {
            level: NoticeLevel::Warning,
            code: "unknown_cli_version".into(),
            message: "Codex 0.190.0 is newer than tested".into(),
            job: None,
            attempt: None,
            lease_epoch: None,
            truncated: false,
        }),
        KnownEvent::Dropped(DroppedEvent {
            original_kind: "otel".into(),
            original_bytes: 845_000,
            job: Some(job),
            attempt: Some(attempt),
            lease_epoch: Some(lease_epoch),
        }),
        KnownEvent::TurnEnded(TurnEndedEvent {
            job,
            attempt,
            lease_epoch,
            turn_id: Some(TurnId::new("turn-1")),
            status: TurnStatus::Completed,
            error: None,
            truncated: false,
        }),
        KnownEvent::SessionInfo(session_info()),
        KnownEvent::UsageSummary(UsageSummaryEvent {
            job,
            attempt,
            lease_epoch,
            source: UsageSource::Otel,
            records: 12,
            dropped: 1,
        }),
    ]
}

fn otel() -> OtelEvent {
    OtelEvent {
        job: Some(JobId::new(1042)),
        attempt: Some(AttemptNo::FIRST),
        lease_epoch: Some(LeaseEpoch::new(3)),
        signal: OtelSignal::Logs,
        records: vec![
            OtelRecord {
                name: "claude_code.api_request".into(),
                time: Some(ts("2026-12-22T15:01:00.125Z")),
                attributes:
                    json!({ "model": "claude-x", "input_tokens": 120, "request_id": "req_1" })
                        .as_object()
                        .cloned()
                        .unwrap_or_default(),
                value: None,
                body: Some(json!("claude_code.api_request")),
            },
            OtelRecord {
                name: "claude_code.token.usage".into(),
                time: None,
                attributes: serde_json::Map::new(),
                value: Some(serde_json::Number::from(1500)),
                body: None,
            },
        ],
        truncated: false,
    }
}

fn session_info() -> SessionInfoEvent {
    SessionInfoEvent {
        job: JobId::new(1042),
        attempt: AttemptNo::FIRST,
        lease_epoch: LeaseEpoch::new(3),
        session_id: Some(SessionId::new("0b3f6e2a-1c4d-4e5f-8a9b-0c1d2e3f4a5b")),
        cli_version: Some("2.3.4".into()),
        model: Some("claude-x".into()),
        billing_mode: Some(BillingMode::Subscription),
        account_hmac: Some(AccountHmac::from_bytes([7; 32])),
        env_fingerprint: Some(Sha256Digest::of(b"fingerprint")),
        env_fingerprint_json: json!({ "cliVersion": "2.3.4", "userSettings": "ab12" })
            .as_object()
            .cloned(),
        active_mcp: Some(vec![ActiveMcpServer {
            name: "mobile".into(),
            status: "connected".into(),
        }]),
        truncated: false,
    }
}

#[test]
fn every_event_kind_round_trips_and_is_listed() {
    let events = every_known_event();
    assert_eq!(events.len(), KnownEvent::KINDS.len());
    for event in events {
        let kind = event.kind();
        let value = round_trip(&NodeEvent::Known(event));
        assert_eq!(value["kind"], kind);
    }
}

#[test]
fn every_step_payload_round_trips() {
    for payload in every_step_payload() {
        let value = round_trip(&payload);
        assert!(value["kind"].is_string());
    }
    let value = round_trip(&step());
    assert_eq!(value["payload"]["kind"], "tool_call");
    assert_eq!(value["payload"]["toolKind"], "command");
    assert_eq!(value["parserVersion"], "codex-app-server/1");
}

#[test]
fn node_frames_round_trip() {
    let frames = [
        NodeFrame::Hello(Hello {
            protocol: PROTOCOL_VERSION,
            token_id: TokenId::new("0123456789abcdef"),
            node_nonce: Nonce::from_bytes([1; 32]),
            node_instance: uuid::<InstanceId>(1),
            boot_id: BootId::new("boot-1"),
            stream_id: uuid::<StreamId>(3),
            generation: Generation::new(7),
            software: Software {
                name: "qarig".into(),
                version: "0.1.0".into(),
            },
        }),
        NodeFrame::Authenticate(Authenticate {
            node_proof: AuthProof::from_bytes([2; 32]),
            highest_seq: Some(Seq::new(99)),
            acked_seq: Some(Seq::new(90)),
            highest_lease_epoch: Some(LeaseEpoch::new(3)),
            highest_job_id: Some(JobId::new(1042)),
            foreign_lease_epoch: Some(LeaseEpoch::new(12)),
            info: node_info(),
            running: vec![running_attempt()],
        }),
        NodeFrame::Heartbeat(Heartbeat {
            node_time: ts("2026-12-22T15:00:00Z"),
            boot_id: BootId::new("boot-1"),
            running: vec![running_attempt()],
            resources: vec![resource_status()],
            free_disk_bytes: Some(50_000_000_000),
            rate_limits: vec![rate_limit()],
            outbox: OutboxStats {
                pending_events: 3,
                pending_bytes: 2_000,
                oldest_pending: Some(ts("2026-12-22T14:59:59Z")),
                dropped_events: 0,
            },
            draining: false,
        }),
        NodeFrame::NodeInfo(node_info()),
        NodeFrame::EventBatch(EventBatch {
            stream_id: uuid::<StreamId>(3),
            generation: Generation::new(7),
            events: every_known_event()
                .into_iter()
                .enumerate()
                .map(|(i, event)| EventEnvelope {
                    seq: Seq::new(100 + i as u64),
                    node_time: ts("2026-12-22T15:00:00Z"),
                    boot_id: BootId::new("boot-1"),
                    moved_from: (i == 0).then(|| StreamPosition {
                        stream_id: uuid::<StreamId>(9),
                        seq: Seq::new(41),
                    }),
                    event: event.into(),
                })
                .collect(),
        }),
        NodeFrame::ProbeResult(ProbeResult {
            probe_id: 5,
            resources: vec![resource_status()],
            runtimes: vec![runtime_info()],
        }),
    ];
    let tags = [
        "hello",
        "authenticate",
        "heartbeat",
        "node_info",
        "event_batch",
        "probe_result",
    ];
    for (frame, tag) in frames.iter().zip(tags) {
        let value = round_trip(frame);
        assert_eq!(value["type"], tag);
        let text = encode_frame(frame).unwrap_or_else(|e| panic!("{e}"));
        let decoded: NodeFrame = decode_frame(&text).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(&decoded, frame);
    }
}

#[test]
fn hub_frames_round_trip() {
    let job = JobId::new(1042);
    let frames = [
        HubFrame::Challenge(Challenge {
            protocol: PROTOCOL_VERSION,
            hub_instance: uuid::<InstanceId>(2),
            hub_nonce: Nonce::from_bytes([3; 32]),
            hub_proof: AuthProof::from_bytes([4; 32]),
        }),
        HubFrame::Welcome(Welcome {
            node: NodeName::new("win-laptop"),
            protocol: Some(PROTOCOL_VERSION),
            last_acked_seq: Some(Seq::new(98)),
            accepts_new_work: false,
            paused_reason: Some(PauseReason::Reconciling),
            heartbeat_interval_s: 10,
            hub_time: ts("2026-12-22T15:00:00Z"),
            blob_token: BlobToken::from_bytes([5; 32]),
            account_hmac_key: Some(AccountHmacKey::from_bytes([6; 32])),
        }),
        HubFrame::Rejected(Rejected {
            code: RejectCode::StaleGeneration,
            message: "generation 6 < 7".into(),
            retry_after_s: None,
        }),
        HubFrame::Ack(Ack {
            stream_id: uuid::<StreamId>(3),
            generation: Generation::new(7),
            upto_seq: Seq::new(111),
        }),
        HubFrame::StartJob(StartJob {
            job,
            task: TaskId::new("claude-code:8f2c"),
            attempt: AttemptNo::FIRST,
            lease_epoch: LeaseEpoch::new(3),
            job_key: Some(JobKey::from_bytes([0xab; 16])),
            agent: snapshot(),
            workspace: WorkspaceSpec::Directory {
                path: "C:/work/app".into(),
            },
            prompt: "Bisect the coupon crash on the phone.".into(),
            checks: vec![CheckSpec {
                id: CheckId::new("A1"),
                title: "The coupon applies".into(),
            }],
            bundles: vec![BlobRef {
                sha256: Sha256Digest::of(b"bundle"),
                size: 4096,
                media_type: Some("application/zip".into()),
            }],
            resources: vec![ResourceName::new("phone")],
            timeout_s: Some(3_600),
            question_wait_s: Some(1_800),
            continues: Some(ContinueFrom {
                job: JobId::new(1040),
                attempt: AttemptNo::FIRST,
                lease_epoch: LeaseEpoch::new(2),
                job_key: None,
                new_session: false,
                git_ref: Some("fix/cookie".into()),
                usage: Some(tokens()),
            }),
            code: Some(CodeBundle {
                commit: COMMIT.into(),
                base: COMMIT.into(),
                requires: vec![COMMIT.into()],
                bundle: BlobRef {
                    sha256: Sha256Digest::of(b"code"),
                    size: 4,
                    media_type: None,
                },
            }),
            files: vec![job_file()],
        }),
        HubFrame::Message(JobMessage {
            job,
            attempt: AttemptNo::FIRST,
            lease_epoch: LeaseEpoch::new(3),
            message: MessageId::from_uuid(uuid::Uuid::from_u128(7)),
            question: None,
            text: "Leave the settings alone".into(),
        }),
        HubFrame::StopJob(StopJob {
            job,
            attempt: AttemptNo::FIRST,
            lease_epoch: LeaseEpoch::new(3),
            reason: StopReason::Requested,
            grace_s: 30,
        }),
        HubFrame::Collect(Collect {
            job,
            attempt: AttemptNo::FIRST,
            lease_epoch: LeaseEpoch::new(3),
            items: CollectItem::ALL.to_vec(),
        }),
        HubFrame::Probe(Probe {
            probe_id: 5,
            resources: vec![],
            runtimes: true,
        }),
        HubFrame::Config(NodeSettings {
            accepts_new_work: true,
            paused_reason: None,
            heartbeat_interval_s: 10,
        }),
    ];
    let tags = [
        "challenge",
        "welcome",
        "rejected",
        "ack",
        "start_job",
        "message",
        "stop_job",
        "collect",
        "probe",
        "config",
    ];
    for (frame, tag) in frames.iter().zip(tags) {
        let value = round_trip(frame);
        assert_eq!(value["type"], tag);
    }
}

#[test]
fn unknown_events_are_preserved() {
    let raw = json!({
        "type": "event_batch",
        "streamId": "00000000-0000-4000-8000-000000000003",
        "generation": 7,
        "events": [
            {
                "seq": 1,
                "nodeTime": "2026-12-22T15:00:00Z",
                "bootId": "boot-1",
                "event": { "kind": "transcript_chunk", "job": 5, "nested": { "a": [1, 2.5, null] } }
            },
            {
                "seq": 2,
                "nodeTime": "2026-12-22T15:00:00Z",
                "bootId": "boot-1",
                "event": { "kind": "job_accepted", "job": 5, "attempt": 1, "leaseEpoch": 2, "addedLater": true }
            }
        ]
    });
    let frame: NodeFrame = serde_json::from_value(raw.clone()).unwrap_or_else(|e| panic!("{e}"));
    let NodeFrame::EventBatch(batch) = &frame else {
        panic!("not an event batch: {frame:?}");
    };
    let NodeEvent::Unknown(unknown) = &batch.events[0].event else {
        panic!("not unknown: {:?}", batch.events[0].event);
    };
    assert_eq!(unknown.kind, "transcript_chunk");
    assert_eq!(batch.events[0].event.class(), EventClass::Output);
    // Unknown fields of known events are ignored (additive changes are compatible).
    assert!(matches!(
        batch.events[1].event,
        NodeEvent::Known(KnownEvent::JobAccepted(_))
    ));
    // The unknown event is serialised back byte-for-byte equivalent.
    let back = serde_json::to_value(&frame).unwrap_or_default();
    assert_eq!(back["events"][0]["event"], raw["events"][0]["event"]);
}

#[test]
fn malformed_events_do_not_fail_their_batch() {
    let raw = json!({
        "type": "event_batch",
        "streamId": "00000000-0000-4000-8000-000000000003",
        "generation": 7,
        "events": [
            {
                "seq": 1,
                "nodeTime": "2026-12-22T15:00:00Z",
                "bootId": "boot-1",
                "event": { "kind": "job_accepted", "job": "not a number" }
            },
            {
                "seq": 2,
                "nodeTime": "2026-12-22T15:00:00Z",
                "bootId": "boot-1",
                "event": { "job": 1 }
            },
            {
                "seq": 3,
                "nodeTime": "2026-12-22T15:00:00Z",
                "bootId": "boot-1",
                "event": { "kind": "job_accepted", "job": 5, "attempt": 1, "leaseEpoch": 2 }
            }
        ]
    });
    let frame: NodeFrame = serde_json::from_value(raw.clone()).unwrap_or_else(|e| panic!("{e}"));
    let NodeFrame::EventBatch(batch) = &frame else {
        panic!("not an event batch: {frame:?}");
    };
    let NodeEvent::Invalid(invalid) = &batch.events[0].event else {
        panic!("not invalid: {:?}", batch.events[0].event);
    };
    assert_eq!(invalid.kind, "job_accepted");
    assert!(!invalid.error.is_empty());
    assert_eq!(batch.events[0].event.class(), EventClass::Lifecycle);
    assert!(matches!(&batch.events[1].event, NodeEvent::Invalid(e) if e.kind.is_empty()));
    assert!(matches!(
        batch.events[2].event,
        NodeEvent::Known(KnownEvent::JobAccepted(_))
    ));
    // Invalid events are serialised back as received.
    assert_eq!(serde_json::to_value(&frame).unwrap_or_default(), raw);
}

#[test]
fn stable_core_enums_tolerate_values_of_later_versions() {
    let rejected: Rejected = serde_json::from_value(json!({
        "code": "too_many_nodes", "message": "x", "retryAfterS": 60
    }))
    .unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(rejected.code, RejectCode::Unknown);
    assert_eq!(rejected.retry_after_s, Some(60));
    let pause: PauseReason =
        serde_json::from_value(json!("maintenance")).unwrap_or(PauseReason::Draining);
    assert_eq!(pause, PauseReason::Unknown);
    let blob: BlobError = serde_json::from_value(json!({
        "code": "quota_exceeded", "message": "x", "status": null
    }))
    .unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(blob.code, BlobErrorCode::Unknown);
}

#[test]
fn protocol_1_1_enums_tolerate_values_of_later_versions() {
    let mut info = serde_json::to_value(session_info()).unwrap_or_default();
    info["billingMode"] = json!("enterprise_pool");
    let parsed: SessionInfoEvent = serde_json::from_value(info).unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(parsed.billing_mode, Some(BillingMode::Unknown));
    let mut snapshot = serde_json::to_value(rate_limit()).unwrap_or_default();
    snapshot["status"] = json!("throttled");
    let parsed: RateLimitSnapshot =
        serde_json::from_value(snapshot).unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(parsed.status, Some(RateLimitStatus::Unknown));
    assert_eq!(
        serde_json::to_value(RateLimitStatus::AllowedWarning).unwrap_or_default(),
        "allowed_warning"
    );
    assert_eq!(
        serde_json::to_value(BillingMode::Subscription).unwrap_or_default(),
        "subscription"
    );
}

/// Values of protocol 1.0 still parse, and 1.1's additions do not change the content hash
/// of a 1.0 event resent to a newer hub (canonical JSON leaves out `null`, `[]`, `{}`, and
/// `requestIdDerived` is left out while `false`).
#[test]
fn protocol_1_0_values_still_parse() {
    let usage = json!({
        "kind": "usage", "job": 5, "attempt": 1, "leaseEpoch": 2,
        "record": {
            "source": "codex_rollout", "requestId": "resp_1", "sessionId": null, "turnId": null,
            "at": null, "modelRequested": null, "modelServed": null, "inputUncached": 1,
            "cacheRead": 2, "cacheWrite": 0, "output": 3, "reasoning": null, "rawUsageJson": {}
        }
    });
    let event: NodeEvent = serde_json::from_value(usage.clone()).unwrap_or_else(|e| panic!("{e}"));
    let NodeEvent::Known(KnownEvent::Usage(parsed)) = &event else {
        panic!("not a usage event: {event:?}");
    };
    assert!(!parsed.record.request_id_derived);
    let back = serde_json::to_value(&event).unwrap_or_default();
    assert_eq!(
        qarig_protocol::canonical_json(&back),
        qarig_protocol::canonical_json(&usage)
    );
    let mut derived = parsed.record.clone();
    derived.request_id_derived = true;
    assert_eq!(
        serde_json::to_value(&derived).unwrap_or_default()["requestIdDerived"],
        true
    );

    let mut info = serde_json::to_value(node_info()).unwrap_or_default();
    if let Some(map) = info.as_object_mut() {
        map.remove("mcpUrls");
        map.remove("mcpSecrets");
        map.insert("mcpCommands".into(), json!(["mobile-mcp"]));
    }
    if let Some(runtime) = info["runtimes"][0].as_object_mut() {
        runtime.remove("capabilities");
    }
    let parsed: NodeInfo = serde_json::from_value(info).unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(
        parsed.mcp_commands,
        vec![McpCommandRule::from("mobile-mcp")]
    );
    assert!(parsed.mcp_urls.is_empty() && parsed.mcp_secrets.is_empty());
    assert_eq!(parsed.runtimes[0].capabilities, None);
    let value = serde_json::to_value(node_info()).unwrap_or_default();
    assert_eq!(
        value["mcpCommands"],
        json!(["C:/tools/mobile-mcp.exe", ["npx", "-y", "some-mcp"]])
    );
    assert_eq!(
        value["runtimes"][0]["capabilities"]["structuredVerdict"],
        true
    );
}

#[test]
fn mcp_command_entries_match_commands_and_argument_prefixes() {
    let args = |list: &[&str]| list.iter().map(|a| (*a).to_owned()).collect::<Vec<_>>();
    let command = McpCommandRule::from("uvx");
    assert!(command.allows("uvx", &[]));
    assert!(command.allows("uvx", &args(&["anything"])));
    assert!(!command.allows("npx", &[]));
    let prefix = McpCommandRule::Prefix(args(&["npx", "-y", "some-mcp"]));
    assert!(prefix.allows("npx", &args(&["-y", "some-mcp"])));
    assert!(prefix.allows("npx", &args(&["-y", "some-mcp", "--port", "1"])));
    assert!(!prefix.allows("npx", &args(&["-y"])));
    assert!(!prefix.allows("npx", &args(&["-y", "other-mcp"])));
    assert!(!prefix.allows("uvx", &args(&["-y", "some-mcp"])));
    assert!(!McpCommandRule::Prefix(vec![]).allows("npx", &[]));
    assert_eq!(prefix.command(), Some("npx"));
}

#[test]
fn version_gating() {
    assert_eq!(PROTOCOL_VERSION, ProtocolVersion::new(1, 8));
    let v1_0 = ProtocolVersion::new(1, 0);
    let v1_1 = ProtocolVersion::new(1, 1);
    for kind in ["session_info", "usage_summary", "otel"] {
        assert_eq!(KnownEvent::version_of(kind), Some(v1_1), "{kind}");
    }
    for kind in KnownEvent::KINDS.iter().filter(|k| {
        !matches!(
            **k,
            "session_info"
                | "usage_summary"
                | "otel"
                | "check_result"
                | "question"
                | "question_answered"
                | "message_result"
        )
    }) {
        assert_eq!(KnownEvent::version_of(kind), Some(v1_0), "{kind}");
    }
    let v1_3 = ProtocolVersion::new(1, 3);
    assert_eq!(KnownEvent::version_of("check_result"), Some(v1_3));
    assert_eq!(CollectItem::Files.introduced_in(), v1_3);
    assert_eq!(KnownEvent::version_of("transcript_chunk"), None);
    assert_eq!(CollectItem::RawOutput.introduced_in(), v1_0);
    assert_eq!(CollectItem::Transcript.introduced_in(), v1_0);
    assert_eq!(CollectItem::Otel.introduced_in(), v1_1);
    assert_eq!(CollectItem::Otel.artifact_kind(), ArtifactKind::Otel);
    assert_eq!(
        serde_json::to_value(CollectItem::Otel).unwrap_or_default(),
        "otel"
    );
}

/// A `collect` naming an item of a later version is still read, so the node uploads the
/// items it knows and skips the other.
#[test]
fn collect_reads_items_of_later_versions() {
    let collect: Collect = serde_json::from_value(json!({
        "job": 3, "attempt": 1, "leaseEpoch": 7,
        "items": ["raw_output", "flight_recording", "otel"]
    }))
    .unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(
        collect.items,
        vec![
            CollectItem::RawOutput,
            CollectItem::Unknown,
            CollectItem::Otel
        ]
    );
    assert!(!CollectItem::ALL.contains(&CollectItem::Unknown));
    assert!(CollectItem::Unknown.introduced_in() > PROTOCOL_VERSION);
}

#[test]
fn session_info_drops_an_oversized_fingerprint() {
    let mut info = session_info();
    info.limit_fingerprint_json();
    assert!(info.env_fingerprint_json.is_some() && !info.truncated);
    let big = "x".repeat(limits::MAX_ENV_FINGERPRINT_JSON_BYTES);
    info.env_fingerprint_json = json!({ "big": big }).as_object().cloned();
    info.limit_fingerprint_json();
    assert_eq!(info.env_fingerprint_json, None);
    assert!(info.truncated);
    assert!(info.env_fingerprint.is_some());
}

/// Test vector of the environment fingerprint (protocol §8.3): the domain, a zero byte
/// and the canonical JSON of the parts.
#[test]
fn env_fingerprint_test_vector() {
    let parts = json!({
        "inputs": [{ "label": "codex-home/config.toml", "missing": true, "sha256": null }],
        "qarig": "0.1.0",
        "git": {}
    });
    let parts = parts.as_object().cloned().unwrap_or_default();
    assert_eq!(
        SessionInfoEvent::fingerprint_of(&parts).to_hex(),
        "af70c40d5a451baeec11e97cff022c1c03af3aaa039d83bbcec97d3434f68061"
    );
    assert_eq!(
        qarig_protocol::node::ENV_FINGERPRINT_DOMAIN,
        "qarig env fingerprint v1"
    );
}

#[test]
fn otel_records_keep_their_numbers() {
    let value = round_trip(&otel());
    assert_eq!(value["signal"], "logs");
    assert_eq!(value["records"][1]["value"], json!(1500));
    assert_eq!(value["records"][0]["attributes"]["request_id"], "req_1");
    let fractional: OtelRecord = serde_json::from_value(json!({
        "name": "claude_code.cost.usage", "value": 0.0125
    }))
    .unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(
        serde_json::to_value(&fractional).unwrap_or_default()["value"],
        json!(0.0125)
    );
    // The placeholder form of 1.0 (`body`, no `records`) is not 1.1's `otel`.
    let placeholder: NodeEvent =
        serde_json::from_value(json!({"kind": "otel", "signal": "logs", "body": {}}))
            .unwrap_or_else(|e| panic!("{e}"));
    assert!(matches!(placeholder, NodeEvent::Invalid(_)));
}

#[test]
fn event_classes() {
    let classes: Vec<EventClass> = every_known_event().iter().map(KnownEvent::class).collect();
    assert_eq!(classes[0], EventClass::Lifecycle);
    assert_eq!(classes[3], EventClass::Output);
    assert_eq!(classes[4], EventClass::Telemetry);
    assert!(EventClass::Lifecycle < EventClass::Telemetry);
    assert!(EventClass::Telemetry < EventClass::Output);
}

#[test]
fn blob_types_round_trip() {
    let status = BlobStatus {
        sha256: Sha256Digest::of(b"x"),
        state: BlobState::Partial,
        received: 8_388_608,
        size: Some(20_000_000),
    };
    round_trip(&status);
    round_trip(&BlobUploadQuery {
        job: JobId::new(1042),
        attempt: AttemptNo::FIRST,
        lease_epoch: LeaseEpoch::new(3),
        kind: Some(ArtifactKind::RawOutput),
        offset: 8_388_608,
        size: 20_000_000,
    });
    round_trip(&BlobError {
        code: BlobErrorCode::OffsetMismatch,
        message: "resume at 8388608".into(),
        status: Some(status),
    });
}

#[test]
fn snapshot_hash_is_stable_and_verified_on_the_received_json() {
    let snap = snapshot();
    assert_eq!(snapshot().hash, snap.hash);
    let mut value = serde_json::to_value(&snap).unwrap_or_default();
    assert!(AgentDefSnapshot::verify_received(&value).is_ok());
    // A field added by a later version is part of the hash the node checks...
    value["definition"]["sandboxProfile"] = json!("strict");
    assert!(AgentDefSnapshot::verify_received(&value).is_err());
    // ...while an unused optional field (null or empty) does not change it.
    let mut value = serde_json::to_value(&snap).unwrap_or_default();
    value["definition"]["sandboxProfile"] = json!(null);
    value["definition"]["mcp"]["mobile"]["filters"] = json!([]);
    assert!(AgentDefSnapshot::verify_received(&value).is_ok());
    // Older nodes still parse a snapshot with unknown fields.
    value["definition"]["requires"]["gpu"] = json!(true);
    value["definition"]["mcp"]["mobile"]["cwd"] = json!("C:/tools");
    assert!(serde_json::from_value::<AgentDefSnapshot>(value).is_ok());
    let mut changed = snap.clone();
    changed.definition.model = Some("other".into());
    let changed = serde_json::to_value(&changed).unwrap_or_default();
    assert!(AgentDefSnapshot::verify_received(&changed).is_err());
}

/// The test vector of `docs/protocol.md` ("Canonical JSON").
#[test]
fn snapshot_hash_test_vector() {
    let definition = json!({
        "runtime": "codex",
        "model": "gpt-6.2-sol",
        "effort": null,
        "instructions": "Test the login.",
        "skills": [],
        "mcp": {},
        "permissions": "read-only",
        "requires": { "resources": ["phone"], "platform": null, "labels": [] },
        "verdict": "structured"
    });
    assert_eq!(
        String::from_utf8(qarig_protocol::canonical_json(&definition)).unwrap_or_default(),
        r#"{"instructions":"Test the login.","model":"gpt-6.2-sol","permissions":"read-only","requires":{"resources":["phone"]},"runtime":"codex","verdict":"structured"}"#
    );
    assert_eq!(
        AgentDefSnapshot::hash_of_value(&definition).to_hex(),
        SNAPSHOT_HASH_VECTOR
    );
}

/// `user_plugins` is left out of a snapshot when it is `false`, so definitions from before
/// protocol 1.2 keep their hash; `true` is part of it.
#[test]
fn user_plugins_do_not_change_other_hashes() {
    let mut definition = ResolvedAgentDef {
        runtime: RuntimeId::Codex,
        model: Some("gpt-6.2-sol".into()),
        effort: None,
        instructions: Some("Test the login.".into()),
        skills: vec![],
        mcp: BTreeMap::new(),
        permissions: Permissions::ReadOnly,
        requires: SnapshotRequirements {
            resources: vec![ResourceName::new("phone")],
            platform: None,
            labels: vec![],
        },
        verdict: VerdictMode::Structured,
        user_plugins: false,
    };
    let hash = |definition: &ResolvedAgentDef| {
        AgentDefSnapshot::compute_hash(definition)
            .unwrap_or_else(|e| panic!("{e}"))
            .to_hex()
    };
    let value = round_trip(&definition);
    assert_eq!(value.get("userPlugins"), None);
    assert_eq!(hash(&definition), SNAPSHOT_HASH_VECTOR);
    definition.user_plugins = true;
    assert_eq!(round_trip(&definition)["userPlugins"], true);
    assert_eq!(hash(&definition), USER_PLUGINS_HASH_VECTOR);
}

/// The same definition with `"userPlugins":true`, computed independently.
const USER_PLUGINS_HASH_VECTOR: &str =
    "2218f6a7c9fbf5cd5c9199b0a3d5b28bae41c2f7349cfa53a3134453854cf405";

/// What 1.1 peers send: every field 1.2 added is missing.
#[test]
fn frames_of_1_1_are_read() {
    let mut info = serde_json::to_value(node_info()).unwrap_or_default();
    let mut limit = serde_json::to_value(rate_limit()).unwrap_or_default();
    for (value, keys) in [
        (&mut info, &["repos", "userPlugins"][..]),
        (&mut limit, &["credits", "spendLimitReached", "main"][..]),
    ] {
        for key in keys {
            let removed = value.as_object_mut().and_then(|o| o.remove(*key));
            assert!(removed.is_some(), "{key}");
        }
    }
    let info: NodeInfo = serde_json::from_value(info).unwrap_or_else(|e| panic!("{e}"));
    assert!(info.repos.is_empty() && !info.user_plugins);
    let limit: RateLimitSnapshot = serde_json::from_value(limit).unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(
        (limit.credits, limit.spend_limit_reached, limit.main),
        (None, None, None)
    );
}

/// `repo_unavailable` is temporary; a hub of 1.1 would read it as lasting, so it gets
/// another temporary reason.
#[test]
fn repo_unavailable_stays_temporary_for_older_hubs() {
    let reason = RejectReason::RepoUnavailable;
    assert_eq!(
        serde_json::to_value(reason).unwrap_or_default(),
        "repo_unavailable"
    );
    assert_eq!(reason.handling(), RejectHandling::RetryLater);
    assert_eq!(reason.narrowed(ProtocolVersion::new(1, 2)), reason);
    let older = reason.narrowed(ProtocolVersion::new(1, 1));
    assert_eq!(older, RejectReason::Capacity);
    assert_eq!(older.handling(), RejectHandling::RetryLater);
    assert_eq!(
        RejectReason::DiskFull.narrowed(ProtocolVersion::new(1, 0)),
        RejectReason::DiskFull
    );
}

const SNAPSHOT_HASH_VECTOR: &str =
    "5a87e01941408f84c3c709c386f7b2ead0a8e3c3087a085ceb6e555a03121bf0";

const COMMIT: &str = "0123456789abcdef0123456789abcdef01234567";

fn job_file() -> JobFile {
    JobFile {
        name: "setup.exe".into(),
        sha256: Sha256Digest::of(b"setup"),
        size: 5,
        directory: false,
        executable: true,
    }
}

fn local_code(bundle: &[u8]) -> LocalCode {
    LocalCode {
        commit: COMMIT.into(),
        requires: vec![COMMIT.into()],
        bundle: Sha256Digest::of(bundle),
        bundle_size: bundle.len() as u64,
        changes: LocalChanges {
            base: COMMIT.into(),
            branch: Some("fix/coupon".into()),
            unpushed_commits: 2,
            changed_files: vec!["src/cart.ts".into()],
            changed_count: 1,
        },
    }
}

fn job_view() -> JobView {
    JobView {
        id: JobId::new(1041),
        task: TaskId::new("claude-code:8f2c"),
        title: "Run checkout E2E on Android 15 emulator".into(),
        agent: AgentName::new("android-tester"),
        runtime: RuntimeId::Codex,
        model: Some("gpt-6.2-sol".into()),
        node: Some(NodeName::new("win-desktop")),
        target_node: Some(NodeName::new("win-desktop")),
        working_directory: Some("C:/worktrees/app-1041-7".into()),
        commit: Some(COMMIT.into()),
        local: Some(local_code(b"code").changes),
        files: vec![job_file()],
        state: JobState::Finished,
        outcome: Some(Outcome::Completed),
        node_outcome: None,
        verdict: Some(Verdict::Failed),
        checks: None,
        question: Some(question()),
        continues: Some(ContinuesView {
            job: JobId::new(1040),
            new_session: false,
        }),
        attempts: 1,
        queued_at: ts("2026-12-22T14:58:00Z"),
        started_at: Some(ts("2026-12-22T14:58:05Z")),
        finished_at: Some(ts("2026-12-22T15:12:43Z")),
        duration_ms: Some(878_000),
        last_activity_at: Some(ts("2026-12-22T15:12:40Z")),
        quiet_since: None,
        tokens: Some(tokens()),
        usage: JobUsage {
            source: JobUsageSource::PerRequest,
            reconciled: Some(true),
        },
        waiting_for: None,
        last_rejection: None,
        stop: None,
        untrusted: JobUntrusted {
            now_doing: Some("Checkout crashes after applying a coupon".into()),
            verdict_summary: Some("Crash reproduced 3/3".into()),
            error: None,
            final_message: Some("Crash reproduced 3/3; stack trace attached.".into()),
            final_message_truncated: false,
        },
    }
}

fn question() -> QuestionView {
    QuestionView {
        question: 2,
        asked_at: ts("2026-12-22T15:01:00Z"),
        expires_at: ts("2026-12-22T15:31:00Z"),
        untrusted_text: "Which account?".into(),
        untrusted_tried: Some("the default one".into()),
    }
}

fn queued_job_view() -> JobView {
    JobView {
        id: JobId::new(1043),
        state: JobState::Queued,
        outcome: None,
        verdict: None,
        attempts: 0,
        node: None,
        target_node: None,
        working_directory: None,
        commit: None,
        started_at: None,
        finished_at: None,
        waiting_for: Some(WaitingFor {
            reason: WaitReason::Resource,
            resource: Some(ResourceName::new("phone")),
            node: Some(NodeName::new("win-laptop")),
            held_by: Some(JobId::new(1042)),
            resets_at: None,
        }),
        last_rejection: Some(Rejection {
            node: NodeName::new("win-laptop"),
            attempt: AttemptNo::FIRST,
            reason: RejectReason::ResourceBusy,
            detail: Some("phone in use by its owner".into()),
            at: ts("2026-12-22T14:59:00Z"),
        }),
        stop: Some(StopInfo {
            requested_at: ts("2026-12-22T15:00:00Z"),
            requested_by: "board".into(),
            reason: None,
        }),
        untrusted: JobUntrusted::default(),
        ..job_view()
    }
}

fn task_view() -> TaskView {
    TaskView {
        id: TaskId::new("claude-code:8f2c"),
        title: Some("Checkout flow regression on Android".into()),
        dispatcher: Some(Dispatcher {
            kind: DispatcherKind::ClaudeCode,
            session_id: Some(SessionId::new("8f2c")),
            turn_id: None,
        }),
        created_at: ts("2026-12-22T14:58:00Z"),
        last_activity_at: Some(ts("2026-12-22T15:12:40Z")),
        counts: TaskCounts {
            total: 3,
            queued: 1,
            active: 1,
            quiet: 0,
            finished: 1,
            by_outcome: BTreeMap::from([(Outcome::Completed, 1)]),
            by_verdict: BTreeMap::from([(Verdict::Failed, 1)]),
        },
    }
}

fn node_view() -> NodeView {
    NodeView {
        name: NodeName::new("win-laptop"),
        os: Some("Windows 11".into()),
        platform: Some(Platform::Windows),
        online: true,
        local: false,
        priority: 20,
        max_parallel: 2,
        running: 1,
        accepts_new_work: true,
        paused_reason: None,
        draining: false,
        tunnel: Some(TunnelView {
            state: TunnelState::Up,
            last_error: Some("connection reset".into()),
            since: ts("2026-12-22T15:00:00Z"),
        }),
        labels: vec![Label::new("android")],
        resources: vec![ResourceView {
            name: ResourceName::new("phone"),
            state: ResourceState::Held,
            held_by: Some(JobId::new(1042)),
            locked: false,
        }],
        commands: true,
        runtimes: vec![RuntimeView {
            runtime: RuntimeId::Codex,
            installed: true,
            version: Some("0.179.0".into()),
            logged_in: Some(true),
            billing_mode: Some("subscription".into()),
            models: runtime_info().models,
            automatic_model: Some("gpt-6.2-sol".into()),
        }],
        rate_limits: vec![rate_limit()],
        quota: vec![QuotaView {
            runtime: RuntimeId::Codex,
            state: QuotaState::CreditsOnly,
            resets_at: Some(ts("2026-12-22T21:40:00Z")),
        }],
        last_seen_at: Some(ts("2026-12-22T15:12:40Z")),
    }
}

fn step_view() -> StepView {
    StepView {
        job: JobId::new(1042),
        attempt: AttemptNo::FIRST,
        seq: 7,
        node_time: ts("2026-12-22T15:01:00.250Z"),
        truncated: false,
        untrusted: step().payload,
    }
}

#[test]
fn api_types_round_trip() {
    let request = DispatchRequest {
        agent: AgentName::new("android-tester"),
        prompt: "Verify the coupon fix on the physical phone.".into(),
        title: Some("Verify coupon fix on physical phone".into()),
        task: None,
        task_title: None,
        dispatcher: Dispatcher {
            kind: DispatcherKind::Codex,
            session_id: Some(SessionId::new("thread-9")),
            turn_id: Some(TurnId::new("turn-3")),
        },
        client_request_id: Some(ClientRequestId::new("req-1")),
        workspace: WorkspaceSpec::GitWorktree {
            repo: RepoName::new("app"),
            git_ref: Some("fix/coupon".into()),
        },
        node: Some(NodeName::new("win-laptop")),
        requires: Requirements {
            resources: vec![ResourceName::new("phone")],
            platform: Some(Platform::Windows),
            labels: vec![],
        },
        timeout_s: Some(3_600),
        checks: vec![],
        model: None,
        effort: None,
        local: None,
        files: vec![],
    };
    let value = round_trip(&request);
    // A request without them hashes as it did before there were any.
    for field in ["local", "files", "model", "effort"] {
        assert_eq!(value.get(field), None, "{field}");
    }
    round_trip(&DispatchRequest {
        model: Some("gpt-6.2-sol".into()),
        effort: Some(Effort::new("high")),
        ..request.clone()
    });
    let with = |bundle: &[u8]| DispatchRequest {
        local: Some(local_code(bundle)),
        files: vec![job_file()],
        ..request.clone()
    };
    round_trip(&with(b"code"));
    let hash = |request: &DispatchRequest| request.idempotency_hash().ok();
    assert_eq!(hash(&with(b"code")), hash(&with(b"packed another way")));
    assert_ne!(hash(&with(b"code")), hash(&request));
    assert_eq!(value["clientRequestId"], "req-1");
    assert_eq!(value["dispatcher"]["kind"], "codex");
    assert_eq!(value["workspace"]["kind"], "git_worktree");
    assert_eq!(value["workspace"]["ref"], "fix/coupon");
    assert_eq!(value["node"], "win-laptop");

    round_trip(&DispatchResponse {
        job: JobId::new(1043),
        task: TaskId::new("codex:thread-9"),
        state: JobState::Queued,
        deduplicated: false,
    });
    let value = round_trip(&job_view());
    assert_eq!(value["outcome"], "completed");
    assert_eq!(
        value["untrusted"]["nowDoing"],
        "Checkout crashes after applying a coupon"
    );
    round_trip(&queued_job_view());
    round_trip(&JobList {
        jobs: vec![job_view()],
        next_before: Some(JobId::new(1041)),
    });
    round_trip(&ListJobsQuery {
        task: Some(TaskId::new("t")),
        state: Some(JobState::Running),
        limit: Some(10),
        before: None,
    });
    round_trip(&StepsQuery::default());
    let value = round_trip(&StepsQuery {
        tail: Some(5),
        kinds: Some(StepKindList(vec![StepKind::Message, StepKind::Error])),
        ..StepsQuery::default()
    });
    assert_eq!(value["kinds"], "message,error");
    round_trip(&ListTasksQuery {
        session: Some(SessionId::new("8f2c")),
        before: Some("opaque".into()),
        limit: Some(20),
    });
    round_trip(&TaskList {
        tasks: vec![task_view()],
        next_before: None,
    });
    round_trip(&StepList {
        steps: vec![step_view()],
        next_after_seq: Some(7),
    });
    let value = round_trip(&task_view());
    assert_eq!(value["counts"]["byOutcome"]["completed"], 1);
    round_trip(&node_view());
    round_trip(&AgentView {
        name: AgentName::new("android-tester"),
        description: None,
        runtime: RuntimeId::Codex,
        model: None,
        effort: None,
        skills: vec![],
        mcp: vec!["mobile".into()],
        permissions: Permissions::WorkspaceWrite,
        requires: Requirements::default(),
        verdict: VerdictMode::Structured,
        nodes: vec![NodeName::new("win-laptop")],
        definition_hash: Sha256Digest::of(b"def"),
    });
    round_trip(&WaitRequest {
        jobs: vec![JobId::new(1041), JobId::new(1042)],
        task: None,
        mode: WaitMode::All,
        attention: Some(4),
        timeout_s: 280,
    });
    round_trip(&WaitResponse {
        finished: vec![job_view()],
        pending: vec![JobId::new(1042)],
        timed_out: true,
        retry_after_s: Some(5),
        attention: vec![AttentionView {
            job: JobId::new(1042),
            kind: AttentionKind::Question,
            at: ts("2026-12-22T15:01:00Z"),
            question: Some(question()),
            waiting_for: None,
        }],
        attention_cursor: 5,
    });
    let by = Dispatcher {
        kind: DispatcherKind::Cli,
        session_id: None,
        turn_id: None,
    };
    round_trip(&SendMessageRequest {
        text: "Use the test account".into(),
        question: Some(2),
        client_request_id: Some(ClientRequestId::new("m-1")),
        by: Some(by.clone()),
    });
    round_trip(&MessageView {
        id: MessageId::new_random(),
        job: JobId::new(1042),
        question: Some(2),
        state: MessageState::Delivered,
        detail: None,
        sent_at: ts("2026-12-22T15:02:00Z"),
    });
    let continued = ContinueRequest {
        prompt: "The cookie is kept now; check again".into(),
        git_ref: Some("fix/cookie".into()),
        only_unfinished: true,
        new_session: false,
        agent: None,
        model: None,
        effort: Some(Effort::new("low")),
        title: None,
        timeout_s: None,
        client_request_id: None,
        dispatcher: by,
        local: None,
        files: vec![job_file()],
    };
    assert_eq!(round_trip(&continued)["ref"], "fix/cookie");
    let hash = |job| continued.idempotency_hash(JobId::new(job)).ok();
    assert_ne!(hash(1), hash(2));
    round_trip(&StopRequest {
        reason: Some("no longer needed".into()),
        by: Some(Dispatcher {
            kind: DispatcherKind::Cli,
            session_id: None,
            turn_id: None,
        }),
    });
    round_trip(&JobActionResponse {
        job: queued_job_view(),
        changed: true,
    });
    round_trip(&AddNodeRequest {
        name: NodeName::new("mac-mini"),
    });
    round_trip(&AddNodeResponse {
        node: NodeName::new("mac-mini"),
        token: NodeToken::generate().expose(),
    });
    round_trip(&NodeActionRequest::default());
    round_trip(&NodeActionResponse {
        node: node_view(),
        changed: true,
    });
    round_trip(&ForgetNodeResponse {
        node: NodeName::new("mac-mini"),
        changed: false,
    });
    assert!(serde_json::from_value::<NodeActionRequest>(json!({ "wait": true })).is_err());
    let counts = BoardCounts {
        running: 1,
        quiet: 0,
        queued: 1,
        failed_today: 1,
    };
    let snapshot = BoardSnapshot {
        generated_at: ts("2026-12-22T15:12:43Z"),
        quiet_after_s: 600,
        counts,
        tasks: vec![task_view()],
        jobs: vec![job_view(), queued_job_view()],
        nodes: vec![node_view()],
        hub_paused: None,
        storage_warnings: vec![StorageWarning {
            kind: StorageWarningKind::NodeLimit,
            node: Some(NodeName::new("win-laptop")),
            bytes: 68_719_476_736,
            limit: 68_719_476_736,
        }],
    };
    round_trip(&snapshot);
    let paused = BoardSnapshot {
        nodes: vec![NodeView {
            accepts_new_work: false,
            paused_reason: Some(PauseReason::Reconciling),
            ..node_view()
        }],
        hub_paused: Some(HubPause {
            nodes: vec![NodeName::new("win-laptop")],
            since: ts("2026-12-22T15:12:00Z"),
        }),
        ..snapshot.clone()
    };
    let value = round_trip(&paused);
    assert_eq!(value["hubPaused"]["nodes"][0], "win-laptop");
    assert_eq!(value["nodes"][0]["pausedReason"], "reconciling");
    for event in [
        BoardEvent::Snapshot { snapshot },
        BoardEvent::Job { job: job_view() },
        BoardEvent::Task { task: task_view() },
        BoardEvent::Node { node: node_view() },
        BoardEvent::Step { step: step_view() },
        BoardEvent::Counts { counts },
    ] {
        let value = round_trip(&event);
        assert_eq!(value["type"], event.event_name());
    }
}

#[test]
fn api_errors_round_trip_and_tolerate_unknown_codes() {
    let errors = [
        ErrorDetail::InvalidRequest {
            field: Some("workspace".into()),
        },
        ErrorDetail::Unauthorized,
        ErrorDetail::Forbidden,
        ErrorDetail::NotFound {
            entity: "job".into(),
            id: "1".into(),
        },
        ErrorDetail::Conflict {
            job: Some(JobId::new(1)),
        },
        ErrorDetail::UnknownAgent {
            agent: AgentName::new("andriod-tester"),
            known: vec![AgentName::new("android-tester")],
        },
        ErrorDetail::UnsatisfiableRequirements {
            missing: vec![MissingRequirement {
                requirement: RequirementKind::Resource,
                value: "phone".into(),
                nodes_with_it: vec![NodeName::new("win-laptop")],
            }],
        },
        ErrorDetail::TaskJobLimit {
            task: TaskId::new("t"),
            limit: 20,
        },
        ErrorDetail::JobLimit { limit: 100 },
        ErrorDetail::PayloadTooLarge { limit: 524_288 },
        ErrorDetail::Unavailable,
        ErrorDetail::DispatchInsideJob,
        ErrorDetail::HubUnreachable,
        ErrorDetail::HubUnverified,
        ErrorDetail::Internal,
    ];
    for detail in errors {
        let exit = detail.cli_exit_code();
        assert!((1..=8).contains(&exit));
        let error = ApiError::new(detail, "explanation");
        let value = round_trip(&error);
        assert!(value["code"].is_string());
        assert_eq!(value["message"], "explanation");
    }
    let value = round_trip(&ApiError::new(
        ErrorDetail::UnsatisfiableRequirements { missing: vec![] },
        "x",
    ));
    assert_eq!(value["code"], "unsatisfiable_requirements");
    let unverified = ApiError::new(ErrorDetail::HubUnverified, "x");
    assert_eq!(round_trip(&unverified)["code"], "hub_unverified");
    assert_eq!(unverified.detail.cli_exit_code(), 8);
    let future: ApiError = serde_json::from_value(json!({
        "code": "added_in_a_later_version",
        "message": "something new",
        "extra": 1
    }))
    .unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(future.detail, ErrorDetail::Other);
    assert_eq!(future.http_status(), 500);

    // A requirement kind of a later hub is read as `other`, so the answer still parses.
    let later: ApiError = serde_json::from_value(json!({
        "code": "unsatisfiable_requirements",
        "message": "no node can run it",
        "missing": [
            {"requirement": "added_in_a_later_version", "value": "x", "nodesWithIt": []},
            {"requirement": "skills", "value": "api-test-kit", "nodesWithIt": ["win-laptop"]}
        ]
    }))
    .unwrap_or_else(|e| panic!("{e}"));
    let ErrorDetail::UnsatisfiableRequirements { missing } = later.detail else {
        panic!("not unsatisfiable_requirements: {later:?}");
    };
    assert_eq!(missing[0].requirement, RequirementKind::Other);
    assert_eq!(missing[0].value, "x");
    assert_eq!(missing[1].requirement, RequirementKind::Skills);
    for (kind, wire) in [
        (RequirementKind::Skills, "skills"),
        (RequirementKind::McpUrl, "mcp_url"),
        (RequirementKind::McpSecret, "mcp_secret"),
        (RequirementKind::Node, "node"),
        (RequirementKind::Repo, "repo"),
        (RequirementKind::UserPlugins, "user_plugins"),
    ] {
        assert_eq!(serde_json::to_value(kind).ok(), Some(json!(wire)));
    }
}

#[test]
fn dispatch_request_refuses_misspelt_fields() {
    let typo = json!({
        "agent": "android-tester",
        "prompt": "x",
        "dispatcher": { "kind": "cli", "sessionId": null, "turnId": null },
        "workspace": { "kind": "directory", "path": "/tmp" },
        "requirements": { "resources": ["phone"] }
    });
    assert!(serde_json::from_value::<DispatchRequest>(typo).is_err());
    let nested_typo = json!({
        "agent": "android-tester",
        "prompt": "x",
        "dispatcher": { "kind": "cli", "sessionId": null, "turnId": null },
        "workspace": { "kind": "directory", "path": "/tmp" },
        "requires": { "resource": ["phone"] }
    });
    assert!(serde_json::from_value::<DispatchRequest>(nested_typo).is_err());
}

/// A misspelt `ref` would run the job on the default branch, so requests refuse unknown
/// fields in `workspace` too; `start_job` ignores them like every frame.
#[test]
fn requests_refuse_misspelt_workspace_fields() {
    let request = |workspace: serde_json::Value| {
        serde_json::from_value::<DispatchRequest>(json!({
            "agent": "android-tester",
            "prompt": "x",
            "dispatcher": { "kind": "cli", "sessionId": null, "turnId": null },
            "workspace": workspace
        }))
    };
    let params = |workspace: serde_json::Value| {
        serde_json::from_value::<mcp::DispatchJobParams>(json!({
            "agent": "android-tester", "prompt": "x", "workspace": workspace
        }))
    };
    for good in [
        json!({ "kind": "directory", "path": "/work" }),
        json!({ "kind": "git_worktree", "repo": "app" }),
        json!({ "kind": "git_worktree", "repo": "app", "ref": null }),
        json!({ "kind": "git_worktree", "repo": "app", "ref": "main" }),
        json!({ "kind": "repository", "repo": "app" }),
    ] {
        assert!(request(good.clone()).is_ok(), "{good}");
        assert!(params(good.clone()).is_ok(), "{good}");
    }
    for bad in [
        json!({ "kind": "git_worktree", "repo": "app", "branch": "main" }),
        json!({ "kind": "git_worktree", "repo": "../app" }),
        json!({ "kind": "git_worktree", "repo": "https://example.com/app.git" }),
        json!({ "kind": "repository", "repo": "app", "ref": "main" }),
        json!({ "kind": "directory", "path": "/work", "repo": "app" }),
    ] {
        assert!(request(bad.clone()).is_err(), "{bad}");
        assert!(params(bad.clone()).is_err(), "{bad}");
    }
    let typo = json!({ "kind": "git_worktree", "repo": "app", "reff": "main" });
    let error = request(typo.clone()).map_or_else(|e| e.to_string(), |_| String::new());
    assert!(error.contains("unknown field `reff`"), "{error}");
    assert_eq!(
        serde_json::from_value::<WorkspaceSpec>(typo).ok(),
        Some(WorkspaceSpec::GitWorktree {
            repo: RepoName::new("app"),
            git_ref: None,
        })
    );
}

/// `node` came after the hashes of the first dispatches were stored: a request that does not
/// name one keeps its hash, so a retry after an upgrade is still recognised.
#[test]
fn dispatch_idempotency_without_a_node_is_unchanged() {
    let request: DispatchRequest = serde_json::from_value(json!({
        "agent": "android-tester",
        "prompt": "x",
        "dispatcher": { "kind": "codex", "sessionId": "thread-1", "turnId": "turn-1" },
        "clientRequestId": "6f1e",
        "workspace": { "kind": "directory", "path": "/work" }
    }))
    .unwrap_or_else(|e| panic!("{e}"));
    let hash = |request: &DispatchRequest| {
        request
            .idempotency_hash()
            .unwrap_or_else(|e| panic!("{e}"))
            .to_hex()
    };
    // Computed independently over the canonical JSON of the request as M1b hashed it.
    assert_eq!(hash(&request), DISPATCH_HASH_VECTOR);
    let placed = DispatchRequest {
        node: Some(NodeName::new("win-laptop")),
        ..request
    };
    assert_ne!(hash(&placed), DISPATCH_HASH_VECTOR);
}

const DISPATCH_HASH_VECTOR: &str =
    "b7863b8177c6f7ebd2c7a41834c4354fe8ba575730dcadb72bee7d08592481dc";

#[test]
fn dispatch_idempotency_ignores_the_turn_only() {
    let request: DispatchRequest = serde_json::from_value(json!({
        "agent": "android-tester",
        "prompt": "x",
        "dispatcher": { "kind": "codex", "sessionId": "thread-1", "turnId": "turn-1" },
        "clientRequestId": "6f1e",
        "workspace": { "kind": "directory", "path": "/work" }
    }))
    .unwrap_or_else(|e| panic!("{e}"));
    let hash = request.idempotency_hash().unwrap_or_else(|e| panic!("{e}"));
    let next_turn = DispatchRequest {
        dispatcher: Dispatcher {
            turn_id: Some(TurnId::new("turn-2")),
            ..request.dispatcher.clone()
        },
        ..request.clone()
    };
    assert_eq!(next_turn.idempotency_hash().ok(), Some(hash));
    let explicit_defaults: DispatchRequest = serde_json::from_value(json!({
        "agent": "android-tester",
        "prompt": "x",
        "title": null,
        "dispatcher": { "kind": "codex", "sessionId": "thread-1", "turnId": null },
        "clientRequestId": "6f1e",
        "workspace": { "kind": "directory", "path": "/work" },
        "requires": {}
    }))
    .unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(explicit_defaults.idempotency_hash().ok(), Some(hash));
    let other_session = DispatchRequest {
        dispatcher: Dispatcher {
            session_id: Some(SessionId::new("thread-2")),
            ..request.dispatcher.clone()
        },
        ..request.clone()
    };
    assert_ne!(other_session.idempotency_hash().ok(), Some(hash));
    let other_prompt = DispatchRequest {
        prompt: "y".into(),
        ..request
    };
    assert_ne!(other_prompt.idempotency_hash().ok(), Some(hash));
}

/// `dispatch_job` takes a directory, or a repository's name with `ref` or `no_worktree`.
#[test]
fn mcp_dispatch_names_a_directory_or_a_repository() {
    let workspace = |fields: serde_json::Value| {
        let mut params = json!({ "agent": "android-tester", "prompt": "x" });
        if let (Some(params), Some(fields)) = (params.as_object_mut(), fields.as_object()) {
            params.extend(fields.clone());
        }
        serde_json::from_value::<mcp::DispatchJobParams>(params)
            .map_err(|e| e.to_string())?
            .into_request(Dispatcher {
                kind: DispatcherKind::Codex,
                session_id: None,
                turn_id: None,
            })
            .map(|request| request.workspace)
            .map_err(str::to_owned)
    };
    let directory = json!({ "kind": "directory", "path": "/work/app" });
    let repo = RepoName::new("app");
    for (fields, expected) in [
        (
            json!({ "workspace": directory, "repo": null, "ref": null }),
            WorkspaceSpec::Directory {
                path: "/work/app".into(),
            },
        ),
        (
            json!({ "repo": "app" }),
            WorkspaceSpec::GitWorktree {
                repo: repo.clone(),
                git_ref: None,
            },
        ),
        (
            json!({ "repo": "app", "ref": "feature/x", "workspace": null }),
            WorkspaceSpec::GitWorktree {
                repo: repo.clone(),
                git_ref: Some("feature/x".into()),
            },
        ),
        (
            json!({ "repo": "app", "no_worktree": true }),
            WorkspaceSpec::Repository { repo },
        ),
    ] {
        assert_eq!(workspace(fields.clone()), Ok(expected), "{fields}");
    }
    for bad in [
        json!({}),
        json!({ "workspace": directory, "repo": "app" }),
        json!({ "workspace": directory, "ref": "main" }),
        json!({ "workspace": directory, "no_worktree": true }),
        json!({ "repo": "app", "ref": "main", "no_worktree": true }),
        json!({ "repo": "https://example.com/app.git" }),
    ] {
        assert!(workspace(bad.clone()).is_err(), "{bad}");
    }
}

#[test]
fn mcp_params_use_snake_case_and_convert() {
    let params: mcp::DispatchJobParams = serde_json::from_value(json!({
        "agent": "android-tester",
        "prompt": "Run the smoke test",
        "client_request_id": "abc",
        "workspace": { "kind": "directory", "path": "/work/app" },
        "requires": { "resources": ["screen"] },
        "timeout_s": 600
    }))
    .unwrap_or_else(|e| panic!("{e}"));
    let request = params
        .into_request(Dispatcher {
            kind: DispatcherKind::Codex,
            session_id: Some(SessionId::new("thread-1")),
            turn_id: None,
        })
        .unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(request.client_request_id, Some(ClientRequestId::new("abc")));
    assert_eq!(request.timeout_s, Some(600));
    let wait: mcp::WaitJobsParams =
        serde_json::from_value(json!({ "jobs": [1, 2], "mode": "all", "timeout_s": 280 }))
            .unwrap_or_else(|e| panic!("{e}"));
    let wait = WaitRequest::from(wait);
    assert_eq!(wait.validate(), Ok(()));
    let steps: mcp::GetJobStepsParams =
        serde_json::from_value(json!({ "job": 7, "tail": 3, "kinds": ["message"] }))
            .unwrap_or_else(|e| panic!("{e}"));
    let query = StepsQuery::from(&steps);
    // A tail without a limit asks for the whole tail.
    assert_eq!(query.limit, Some(3));
    let page: mcp::GetJobStepsParams =
        serde_json::from_value(json!({ "job": 7 })).unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(
        StepsQuery::from(&page).limit,
        Some(mcp::DEFAULT_STEPS_LIMIT)
    );
    assert_eq!(query.kinds, Some(StepKindList(vec![StepKind::Message])));
    let stop: mcp::StopJobParams =
        serde_json::from_value(json!({ "job": 7 })).unwrap_or_else(|e| panic!("{e}"));
    let stop = stop.into_request(Dispatcher {
        kind: DispatcherKind::Codex,
        session_id: Some(SessionId::new("thread-1")),
        turn_id: None,
    });
    assert_eq!(stop.by.map(|by| by.kind), Some(DispatcherKind::Codex));
}

#[test]
fn runtime_ids_parse_and_print() {
    let cases = [
        ("codex", RuntimeId::Codex),
        ("claude-code", RuntimeId::ClaudeCode),
        ("acp:gemini", RuntimeId::Acp("gemini".into())),
        ("acp:my-agent.v2_x", RuntimeId::Acp("my-agent.v2_x".into())),
    ];
    for (text, id) in cases {
        assert_eq!(text.parse::<RuntimeId>().as_ref(), Ok(&id));
        assert_eq!(id.to_string(), text);
        assert_eq!(
            serde_json::to_string(&id).unwrap_or_default(),
            format!("\"{text}\"")
        );
    }
    for bad in [
        "",
        "Codex",
        "claude",
        "acp:",
        "acp:Gemini",
        "acp:-x",
        "acp:a b",
    ] {
        assert!(bad.parse::<RuntimeId>().is_err(), "{bad} should not parse");
    }
    assert!(matches!(
        "gemini".parse::<RuntimeId>(),
        Err(ParseRuntimeIdError::Unknown(_))
    ));
    assert!(matches!(
        "acp:".parse::<RuntimeId>(),
        Err(ParseRuntimeIdError::InvalidAcpName(_))
    ));
    assert!(serde_json::from_str::<RuntimeId>("\"acp:\"").is_err());
}

#[test]
fn wire_spellings() {
    assert_eq!(
        serde_json::to_value(Outcome::QuotaExhausted).unwrap_or_default(),
        "quota_exhausted"
    );
    assert_eq!(
        serde_json::to_value(Permissions::WorkspaceWrite).unwrap_or_default(),
        "workspace-write"
    );
    assert_eq!(
        serde_json::to_value(DispatcherKind::ClaudeCode).unwrap_or_default(),
        "claude-code"
    );
    assert_eq!(
        serde_json::to_value(VerdictMode::Off).unwrap_or_default(),
        "none"
    );
    assert_eq!(
        serde_json::to_value(JobId::new(7)).unwrap_or_default(),
        json!(7)
    );
}
