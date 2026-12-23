//! Serde round trips for every top-level message, unknown-event preservation, runtime id
//! parsing and wire spellings.

use std::collections::BTreeMap;
use std::fmt::Debug;

use colonyctl_protocol::api::{
    AgentView, ApiError, BoardCounts, BoardEvent, BoardSnapshot, DispatchRequest, DispatchResponse,
    ErrorDetail, HubPause, JobActionResponse, JobList, JobUntrusted, JobView, ListJobsQuery,
    ListTasksQuery, MissingRequirement, NodeView, Rejection, RequirementKind, ResourceView,
    RuntimeView, StepKindList, StepList, StepView, StepsQuery, StopInfo, StopRequest, TaskCounts,
    TaskList, TaskView, WaitMode, WaitReason, WaitRequest, WaitResponse, WaitingFor, mcp,
};
use colonyctl_protocol::domain::{
    AgentDefSnapshot, Dispatcher, DispatcherKind, Effort, JobState, Outcome, ParseRuntimeIdError,
    Permissions, Platform, Requirements, ResolvedAgentDef, RuntimeId, SkillRef, SnapshotMcpServer,
    SnapshotRequirements, Verdict, VerdictMode, VerdictReport, WorkspaceSpec,
};
use colonyctl_protocol::ids::{
    AgentName, ArtifactName, AttemptNo, BootId, ClientRequestId, Generation, InstanceId, JobId,
    Label, LeaseEpoch, NodeName, ResourceName, Seq, SessionId, StreamId, TaskId, TurnId,
};
use colonyctl_protocol::node::auth::{AccountHmacKey, AuthProof, BlobToken, Nonce, TokenId};
use colonyctl_protocol::node::blob::{
    BlobError, BlobErrorCode, BlobRef, BlobState, BlobStatus, BlobUploadQuery,
};
use colonyctl_protocol::node::{
    Ack, ArtifactEvent, ArtifactKind, AttemptPhase, Authenticate, Challenge, Collect, CollectItem,
    DroppedEvent, EventBatch, EventClass, EventEnvelope, ExitInfo, Heartbeat, Hello, HubFrame,
    JobAccepted, JobFinished, JobRejected, JobStarted, KnownEvent, NodeEvent, NodeFrame, NodeInfo,
    NodeSettings, NoticeEvent, NoticeLevel, OsInfo, OtelEvent, OutboxStats, PROTOCOL_VERSION,
    PauseReason, Probe, ProbeResult, ProcessEnd, ProcessIdentity, RateLimitEvent, RejectCode,
    RejectReason, Rejected, ResourceInfo, ResourceState, ResourceStatus, RunningAttempt,
    RuntimeInfo, Software, StartJob, StepEvent, StopJob, StopReason, StreamPosition,
    TurnEndedEvent, TurnStatus, UsageEvent, UsageTotalsEvent, Welcome, decode_frame, encode_frame,
};
use colonyctl_protocol::steps::{
    FileChangeKind, PlanEntry, PlanEntryStatus, RawSpan, Step, StepKind, StepPayload, ToolKind,
    ToolStatus,
};
use colonyctl_protocol::usage::{
    CumulativeUsage, RateLimitSnapshot, TokenCounts, UsageRecord, UsageSource,
};
use colonyctl_protocol::{Sha256Digest, Timestamp};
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
    };
    AgentDefSnapshot::new(AgentName::new("android-tester"), false, definition)
        .unwrap_or_else(|e| panic!("{e}"))
}

fn running_attempt() -> RunningAttempt {
    RunningAttempt {
        job: JobId::new(1042),
        attempt: AttemptNo::FIRST,
        lease_epoch: LeaseEpoch::new(3),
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
    }
}

fn node_info() -> NodeInfo {
    NodeInfo {
        software: Software {
            name: "colonyctl".into(),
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
        mcp_commands: vec!["C:/tools/mobile-mcp.exe".into()],
        workspace_roots: vec!["C:/work".into()],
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
            event: colonyctl_protocol::steps::lifecycle::TURN_STARTED.into(),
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
        KnownEvent::Otel(OtelEvent {
            job: Some(job),
            attempt: None,
            lease_epoch: None,
            signal: "metrics".into(),
            body: json!({ "opaque": true }),
        }),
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
    ]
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
                name: "colonyctl".into(),
                version: "0.1.0".into(),
            },
        }),
        NodeFrame::Authenticate(Authenticate {
            node_proof: AuthProof::from_bytes([2; 32]),
            highest_seq: Some(Seq::new(99)),
            acked_seq: Some(Seq::new(90)),
            highest_lease_epoch: Some(LeaseEpoch::new(3)),
            highest_job_id: Some(JobId::new(1042)),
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
            agent: snapshot(),
            workspace: WorkspaceSpec::Directory {
                path: "C:/work/app".into(),
            },
            prompt: "Bisect the coupon crash on the phone.".into(),
            bundles: vec![BlobRef {
                sha256: Sha256Digest::of(b"bundle"),
                size: 4096,
                media_type: Some("application/zip".into()),
            }],
            resources: vec![ResourceName::new("phone")],
            timeout_s: Some(3_600),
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
            items: vec![CollectItem::RawOutput, CollectItem::Transcript],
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
        String::from_utf8(colonyctl_protocol::canonical_json(&definition)).unwrap_or_default(),
        r#"{"instructions":"Test the login.","model":"gpt-6.2-sol","permissions":"read-only","requires":{"resources":["phone"]},"runtime":"codex","verdict":"structured"}"#
    );
    assert_eq!(
        AgentDefSnapshot::hash_of_value(&definition).to_hex(),
        SNAPSHOT_HASH_VECTOR
    );
}

const SNAPSHOT_HASH_VECTOR: &str =
    "65d976dc1ced16d14a25c07d4f54ddf26066026e42e2084ba3e5595cbac6b14a";

fn job_view() -> JobView {
    JobView {
        id: JobId::new(1041),
        task: TaskId::new("claude-code:8f2c"),
        title: "Run checkout E2E on Android 15 emulator".into(),
        agent: AgentName::new("android-tester"),
        runtime: RuntimeId::Codex,
        model: Some("gpt-6.2-sol".into()),
        node: Some(NodeName::new("win-desktop")),
        state: JobState::Finished,
        outcome: Some(Outcome::Completed),
        node_outcome: None,
        verdict: Some(Verdict::Failed),
        attempts: 1,
        queued_at: ts("2026-12-22T14:58:00Z"),
        started_at: Some(ts("2026-12-22T14:58:05Z")),
        finished_at: Some(ts("2026-12-22T15:12:43Z")),
        duration_ms: Some(878_000),
        last_activity_at: Some(ts("2026-12-22T15:12:40Z")),
        quiet_since: None,
        tokens: Some(tokens()),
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

fn queued_job_view() -> JobView {
    JobView {
        id: JobId::new(1043),
        state: JobState::Queued,
        outcome: None,
        verdict: None,
        attempts: 0,
        node: None,
        started_at: None,
        finished_at: None,
        waiting_for: Some(WaitingFor {
            reason: WaitReason::Resource,
            resource: Some(ResourceName::new("phone")),
            node: Some(NodeName::new("win-laptop")),
            held_by: Some(JobId::new(1042)),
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
        labels: vec![Label::new("android")],
        resources: vec![ResourceView {
            name: ResourceName::new("phone"),
            state: ResourceState::Held,
            held_by: Some(JobId::new(1042)),
        }],
        runtimes: vec![RuntimeView {
            runtime: RuntimeId::Codex,
            installed: true,
            version: Some("0.179.0".into()),
            logged_in: Some(true),
        }],
        rate_limits: vec![rate_limit()],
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
            repo: "C:/work/app".into(),
            git_ref: "main".into(),
            branch: Some("fix/coupon".into()),
        },
        requires: Requirements {
            resources: vec![ResourceName::new("phone")],
            platform: Some(Platform::Windows),
            labels: vec![],
        },
        timeout_s: Some(3_600),
    };
    let value = round_trip(&request);
    assert_eq!(value["clientRequestId"], "req-1");
    assert_eq!(value["dispatcher"]["kind"], "codex");
    assert_eq!(value["workspace"]["kind"], "git_worktree");
    assert_eq!(value["workspace"]["ref"], "main");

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
        definition_hash: Sha256Digest::of(b"def"),
    });
    round_trip(&WaitRequest {
        jobs: vec![JobId::new(1041), JobId::new(1042)],
        task: None,
        mode: WaitMode::All,
        timeout_s: 280,
    });
    round_trip(&WaitResponse {
        finished: vec![job_view()],
        pending: vec![JobId::new(1042)],
        timed_out: true,
        retry_after_s: Some(5),
    });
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
    let request = params.into_request(Dispatcher {
        kind: DispatcherKind::Codex,
        session_id: Some(SessionId::new("thread-1")),
        turn_id: None,
    });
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
