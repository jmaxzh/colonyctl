//! The node protocol against a real hub, driven by a scripted fake node
//! (`docs/protocol.md`).

mod common;

use std::time::Duration;

use common::{
    FakeNode, NodeSpec, TestHub, TestResult, node_info, raw_socket, recv_frame, send_frame,
};
use qarig_protocol::Timestamp;
use qarig_protocol::domain::{Outcome, Verdict, VerdictReport};
use qarig_protocol::ids::{AttemptNo, InstanceId, JobId, LeaseEpoch, ResourceName, Seq};
use qarig_protocol::node::auth::{NodeToken, Nonce};
use qarig_protocol::node::blob::BlobStatus;
use qarig_protocol::node::{
    AttemptPhase, ExitInfo, HubFrame, JobAccepted, JobFinished, JobRejected, JobStarted,
    KnownEvent, NodeFrame, PauseReason, ProbeResult, ProcessEnd, ProcessIdentity, RejectCode,
    RejectReason, ResourceState, ResourceStatus, RunningAttempt, StartJob, StepEvent, StopReason,
};
use qarig_protocol::node::{Collect, CollectItem};
use qarig_protocol::steps::{Step, StepPayload};
use serde_json::json;

fn accepted(start: &StartJob) -> KnownEvent {
    KnownEvent::JobAccepted(JobAccepted {
        job: start.job,
        attempt: start.attempt,
        lease_epoch: start.lease_epoch,
    })
}

fn started(start: &StartJob) -> KnownEvent {
    KnownEvent::JobStarted(JobStarted {
        job: start.job,
        attempt: start.attempt,
        lease_epoch: start.lease_epoch,
        session_id: Some(qarig_protocol::ids::SessionId::new(format!(
            "thread-{}",
            start.job.get()
        ))),
        process: ProcessIdentity {
            pid: 4242,
            start_time: 7,
        },
        runtime_version: Some("0.179.0".into()),
        working_directory: "/work/repo".into(),
        transcript_path: None,
        model: Some("gpt-6.2-sol".into()),
        quota_start: None,
        commit: None,
    })
}

fn finished(start: &StartJob, outcome: Outcome, end: ProcessEnd) -> KnownEvent {
    KnownEvent::JobFinished(JobFinished {
        job: start.job,
        attempt: start.attempt,
        lease_epoch: start.lease_epoch,
        outcome,
        verdict: None,
        exit: Some(ExitInfo {
            code: Some(0),
            signal: None,
            end,
        }),
        stop_requested: false,
        duration_ms: Some(1500),
        error: None,
        tree_gone: true,
        truncated: false,
        quota_end: None,
        checks: vec![],
    })
}

fn rejected(start: &StartJob, reason: RejectReason) -> KnownEvent {
    KnownEvent::JobRejected(JobRejected {
        job: start.job,
        attempt: start.attempt,
        lease_epoch: start.lease_epoch,
        reason,
        detail: Some("details".into()),
        truncated: false,
    })
}

fn running(start: &StartJob, phase: AttemptPhase) -> RunningAttempt {
    RunningAttempt {
        job: start.job,
        attempt: start.attempt,
        lease_epoch: start.lease_epoch,
        job_key: None,
        phase,
        process: None,
        session_id: None,
        stop_requested: false,
    }
}

fn notice(code: &str) -> serde_json::Value {
    json!({"kind": "notice", "level": "info", "code": code, "message": "m", "job": null})
}

async fn start_job(node: &mut FakeNode) -> TestResult<StartJob> {
    match node.command().await? {
        HubFrame::StartJob(start) => Ok(start),
        other => Err(format!("expected start_job, got {other:?}").into()),
    }
}

async fn stop_job(node: &mut FakeNode) -> TestResult<qarig_protocol::node::StopJob> {
    match node.command().await? {
        HubFrame::StopJob(stop) => Ok(stop),
        other => Err(format!("expected stop_job, got {other:?}").into()),
    }
}

/// Connects a fake node that must be accepted.
async fn connect(hub: &TestHub, spec: NodeSpec) -> TestResult<FakeNode> {
    FakeNode::connect(&hub.hub.node_url(), spec)
        .await?
        .map_err(|r| format!("rejected: {r:?}").into())
}

#[tokio::test]
async fn authentication_failures() -> TestResult {
    let hub = TestHub::start().await?;
    let url = hub.hub.node_url();
    // An unknown token id is rejected before `challenge`.
    let stranger = NodeSpec::new(NodeToken::generate(), node_info(&[]));
    let result = FakeNode::connect(&url, stranger).await?;
    let Err(rejection) = result else {
        return Err("an unknown token authenticated".into());
    };
    assert_eq!(rejection.code, RejectCode::AuthFailed);
    assert_eq!(rejection.retry_after_s, None);

    // The right id with the wrong secret gets a challenge, then auth_failed.
    let token = hub.provision("win-laptop").await?;
    let forged: NodeToken = format!("qnode1.{}.{}", token.id(), "ab".repeat(32)).parse()?;
    let mut ws = raw_socket(&url).await?;
    let spec = NodeSpec::new(forged, node_info(&[]));
    send_frame(&mut ws, &common::hello(&spec, Nonce::random())).await?;
    let Some(HubFrame::Challenge(challenge)) = recv_frame(&mut ws, common::WAIT).await? else {
        return Err("expected a challenge".into());
    };
    // The node would refuse this hub (wrong key); a forger answers anyway.
    send_frame(
        &mut ws,
        &NodeFrame::Authenticate(qarig_protocol::node::Authenticate {
            node_proof: "00".repeat(32).parse()?,
            highest_seq: None,
            acked_seq: None,
            highest_lease_epoch: None,
            highest_job_id: None,
            foreign_lease_epoch: None,
            info: node_info(&[]),
            running: vec![],
        }),
    )
    .await?;
    let _ = challenge;
    match recv_frame(&mut ws, common::WAIT).await? {
        Some(HubFrame::Rejected(r)) => assert_eq!(r.code, RejectCode::AuthFailed),
        other => return Err(format!("expected auth_failed, got {other:?}").into()),
    }
    assert_eq!(
        hub.count("SELECT count(*) FROM node_streams")?,
        0,
        "nothing changes before authentication"
    );

    // Browsers always send Origin; the node port refuses such requests.
    let mut request =
        tokio_tungstenite::tungstenite::client::IntoClientRequest::into_client_request(
            url.as_str(),
        )?;
    request
        .headers_mut()
        .insert("Origin", "http://attacker.example".parse()?);
    assert!(tokio_tungstenite::connect_async(request).await.is_err());

    // A re-provisioned node's old token stops working.
    let old = FakeNode::connect(&url, NodeSpec::new(token, node_info(&[]))).await?;
    assert!(old.is_ok());
    let mut old = old.map_err(|r| format!("{r:?}"))?;
    let _new = hub.provision("win-laptop").await?;
    match old.frame().await? {
        Some(HubFrame::Rejected(r)) => assert_eq!(r.code, RejectCode::AuthFailed),
        other => return Err(format!("expected rejected, got {other:?}").into()),
    }
    hub.shutdown().await
}

#[tokio::test]
async fn a_newer_connection_supersedes_the_older_one() -> TestResult {
    let hub = TestHub::start().await?;
    let token = hub.provision("win-laptop").await?;
    let spec = NodeSpec::new(token, node_info(&[]));
    let mut first = FakeNode::connect(&hub.hub.node_url(), spec.clone())
        .await?
        .map_err(|r| format!("{r:?}"))?;
    let mut newer = spec.clone();
    newer.generation = qarig_protocol::ids::Generation::new(2);
    let _second = FakeNode::connect(&hub.hub.node_url(), newer)
        .await?
        .map_err(|r| format!("{r:?}"))?;
    match first.frame().await? {
        Some(HubFrame::Rejected(r)) => assert_eq!(r.code, RejectCode::Superseded),
        other => return Err(format!("expected superseded, got {other:?}").into()),
    }
    // The older generation of the same stream is stale now.
    let stale = FakeNode::connect(&hub.hub.node_url(), spec).await?;
    assert!(matches!(stale, Err(r) if r.code == RejectCode::StaleGeneration));
    hub.shutdown().await
}

#[tokio::test]
async fn events_are_deduplicated_and_acked_cumulatively_across_gaps() -> TestResult {
    let hub = TestHub::start().await?;
    let mut node = hub.node("win-laptop", node_info(&[])).await?;
    assert_eq!(node.welcome.last_acked_seq, None);
    assert!(node.welcome.accepts_new_work);
    assert_eq!(
        node.send_raw_events(vec![(1, notice("a")), (2, notice("b"))])
            .await?,
        2
    );
    // Resending is safe.
    assert_eq!(
        node.send_raw_events(vec![(1, notice("a")), (2, notice("b"))])
            .await?,
        2
    );
    // A gap holds the ack back; events beyond it are kept.
    assert_eq!(
        node.send_raw_events(vec![(4, notice("d")), (5, notice("e"))])
            .await?,
        2
    );
    assert_eq!(node.send_raw_events(vec![(3, notice("c"))]).await?, 5);
    assert_eq!(hub.count("SELECT count(*) FROM node_events")?, 5);
    assert_eq!(hub.count("SELECT acked_seq FROM node_streams")?, 5);
    // A resent event with other content means the outbox was reused: stale_stream.
    node.send(&NodeFrame::EventBatch(qarig_protocol::node::EventBatch {
        stream_id: node.spec.stream,
        generation: node.spec.generation,
        events: vec![qarig_protocol::node::EventEnvelope {
            seq: Seq::new(2),
            node_time: Timestamp::now(),
            boot_id: node.spec.boot.clone(),
            moved_from: None,
            event: serde_json::from_value(notice("other"))?,
        }],
    }))
    .await?;
    match node.frame().await? {
        Some(HubFrame::Ack(_)) => match node.frame().await? {
            Some(HubFrame::Rejected(r)) => assert_eq!(r.code, RejectCode::StaleStream),
            other => return Err(format!("expected stale_stream, got {other:?}").into()),
        },
        Some(HubFrame::Rejected(r)) => assert_eq!(r.code, RejectCode::StaleStream),
        other => return Err(format!("expected stale_stream, got {other:?}").into()),
    }
    hub.shutdown().await
}

#[tokio::test]
async fn unknown_and_invalid_events_are_stored_and_acknowledged() -> TestResult {
    let hub = TestHub::start().await?;
    let mut node = hub.node("win-laptop", node_info(&[])).await?;
    let acked = node
        .send_raw_events(vec![
            (1, json!({"kind": "gpu_temperature", "celsius": 71})),
            (2, json!({"kind": "job_finished", "job": "not a number"})),
            // A window of 0 minutes violates `rate_limits`' CHECK.
            (3, json!({"kind": "rate_limit", "job": null, "attempt": null, "snapshot": {
                "runtime": "codex", "limitId": "primary", "plan": null, "windowMinutes": 0, "used": null,
                "limit": null, "usedPercent": null, "resetsAt": null, "observedAt": "2026-12-22T15:00:00Z"
            }})),
            (4, notice("after")),
        ])
        .await?;
    assert_eq!(acked, 4, "no single event stops the stream");
    let db = hub.db()?;
    let rows: Vec<(i64, String, i64, i64, Option<String>)> = db
        .prepare("SELECT seq, kind, known, applied, error FROM node_events ORDER BY seq")?
        .query_map([], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
        })?
        .collect::<Result<_, _>>()?;
    assert_eq!(
        (rows[0].1.as_str(), rows[0].2, rows[0].3),
        ("gpu_temperature", 0, 0)
    );
    assert_eq!((rows[1].2, rows[1].3), (1, 0));
    assert!(rows[1].4.is_some(), "an unreadable event keeps its error");
    assert_eq!(
        rows[2].3, 0,
        "a constraint violation rolls back that event only"
    );
    assert!(
        rows[2].4.as_deref().is_some_and(|e| e.contains("CHECK")),
        "{:?}",
        rows[2].4
    );
    assert_eq!((rows[3].1.as_str(), rows[3].3), ("notice", 1));
    hub.shutdown().await
}

#[tokio::test]
async fn a_job_runs_to_completion() -> TestResult {
    let hub = TestHub::start().await?;
    let mut node = hub.node("win-laptop", node_info(&[])).await?;
    let job = hub.api.dispatch_ok("tester", "Test the login.").await?;
    let start = start_job(&mut node).await?;
    assert_eq!(start.job.get(), job);
    assert_eq!(start.attempt, AttemptNo::FIRST);
    assert_eq!(start.prompt, "Test the login.");
    qarig_protocol::domain::AgentDefSnapshot::verify_received(&serde_json::to_value(
        &start.agent,
    )?)?;
    node.events(vec![accepted(&start), started(&start)]).await?;
    hub.api.job_until(job, |j| j["state"] == "running").await?;
    let step = KnownEvent::Step(StepEvent {
        job: start.job,
        lease_epoch: start.lease_epoch,
        step: Step {
            attempt: start.attempt,
            seq: 1,
            node_time: Timestamp::now(),
            source: None,
            parser_version: "test/1".into(),
            truncated: false,
            turn_id: Some(qarig_protocol::ids::TurnId::new("turn-1")),
            parent_call_id: None,
            payload: StepPayload::Message {
                markdown: "All checks passed.".into(),
            },
        },
    });
    let mut end = finished(&start, Outcome::Completed, ProcessEnd::Exited);
    if let KnownEvent::JobFinished(f) = &mut end {
        f.verdict = Some(VerdictReport {
            verdict: Verdict::Passed,
            summary: "works".into(),
        });
    }
    node.events(vec![step, end]).await?;
    let (_, waited) = hub
        .api
        .post("/api/v1/wait", &json!({"jobs": [job], "timeoutS": 10}))
        .await?;
    let view = &waited["finished"][0];
    assert_eq!(view["outcome"], "completed");
    assert_eq!(view["verdict"], "passed");
    assert_eq!(view["node"], "win-laptop");
    assert_eq!(view["durationMs"], 1500);
    assert_eq!(view["untrusted"]["verdictSummary"], "works");
    assert_eq!(view["untrusted"]["finalMessage"], "All checks passed.");
    let steps: serde_json::Value = hub.api.get(&format!("/api/v1/jobs/{job}/steps")).await?;
    assert_eq!(
        steps["steps"][0]["untrusted"]["markdown"],
        "All checks passed."
    );
    assert_eq!(hub.count("SELECT count(*) FROM turns")?, 1);
    assert_eq!(
        hub.count("SELECT count(*) FROM leases WHERE released_at_ms IS NULL")?,
        0
    );
    hub.shutdown().await
}

#[tokio::test]
async fn start_job_is_resent_only_on_a_new_connection() -> TestResult {
    let hub = TestHub::start().await?;
    let mut node = hub.node("win-laptop", node_info(&[])).await?;
    let job = hub.api.dispatch_ok("tester", "x").await?;
    let start = start_job(&mut node).await?;
    // A heartbeat on the same connection that does not list the attempt changes nothing.
    node.heartbeat(vec![]).await?;
    node.no_command(Duration::from_millis(300)).await?;
    let spec = node.spec.clone();
    node.close().await?;
    let mut again = FakeNode::connect(&hub.hub.node_url(), spec)
        .await?
        .map_err(|r| format!("{r:?}"))?;
    let resent = start_job(&mut again).await?;
    assert_eq!(resent.job.get(), job);
    assert_eq!(resent.attempt, start.attempt);
    assert_eq!(resent.lease_epoch, start.lease_epoch);
    hub.shutdown().await
}

/// A repository that cannot be fetched now is a temporary reason (protocol 1.2): the job
/// goes back to the queue and to the same node at its next heartbeat.
#[tokio::test]
async fn a_repository_that_cannot_be_fetched_is_tried_again() -> TestResult {
    let hub = TestHub::start().await?;
    let mut node = hub.node("win-laptop", node_info(&[])).await?;
    let job = hub.api.dispatch_ok("tester", "x").await?;
    let first = start_job(&mut node).await?;
    node.events(vec![rejected(&first, RejectReason::RepoUnavailable)])
        .await?;
    let view = hub.api.job(job).await?;
    assert_eq!(view["state"], "queued", "{view}");
    assert_eq!(view["lastRejection"]["reason"], "repo_unavailable");
    node.heartbeat(vec![]).await?;
    let second = start_job(&mut node).await?;
    assert_eq!(second.attempt.get(), first.attempt.get() + 1);
    hub.shutdown().await
}

#[tokio::test]
async fn rejections_are_handled_by_reason() -> TestResult {
    let hub = TestHub::start().await?;
    let mut node = hub.node("win-laptop", node_info(&[])).await?;
    let job = hub.api.dispatch_ok("tester", "x").await?;
    let first = start_job(&mut node).await?;
    // Temporary: back to the queue, offered again after the node's next heartbeat.
    node.events(vec![rejected(&first, RejectReason::ResourceBusy)])
        .await?;
    let view = hub.api.job_until(job, |j| j["state"] == "queued").await?;
    assert_eq!(view["lastRejection"]["reason"], "resource_busy");
    node.no_command(Duration::from_millis(1500)).await?;
    let view = hub.api.job(job).await?;
    assert_eq!(view["waitingFor"]["reason"], "rejected");
    node.heartbeat(vec![]).await?;
    let second = start_job(&mut node).await?;
    assert_eq!(second.attempt.get(), 2);
    assert!(second.lease_epoch > first.lease_epoch);
    // Lasting: the only node is excluded, so the job ends as infra_error.
    node.events(vec![rejected(&second, RejectReason::PolicyDenied)])
        .await?;
    let view = hub.api.job_until(job, |j| j["state"] == "finished").await?;
    assert_eq!(view["outcome"], "infra_error");
    assert_eq!(view["untrusted"]["error"], "policy_denied: details");
    hub.shutdown().await
}

/// Moves the time of a job's rejected attempt back by `ms`, as if the rejection were
/// older: the scheduler reads it from the database at every pass.
fn age_rejection(hub: &TestHub, start: &StartJob, ms: i64) -> TestResult {
    let changed = hub.write_db(&format!(
        "UPDATE attempts SET ended_at_ms = ended_at_ms - {ms}
         WHERE job = {} AND attempt = {} AND phase = 'rejected'",
        start.job.get(),
        start.attempt.get()
    ))?;
    assert_eq!(changed, 1);
    Ok(())
}

/// A node that keeps rejecting a job for a temporary reason (here its disk stays above
/// the watermark) does not get it back at every heartbeat: from the second rejection in
/// a row the hub also waits, 15 s, then 30 s, doubling up to 10 minutes (protocol §7.3).
#[tokio::test]
async fn repeated_temporary_rejections_back_off() -> TestResult {
    let hub = TestHub::start().await?;
    let mut node = hub.node("win-laptop", node_info(&[])).await?;
    let job = hub.api.dispatch_ok("tester", "x").await?;
    let first = start_job(&mut node).await?;
    node.events(vec![rejected(&first, RejectReason::DiskFull)])
        .await?;
    hub.api.job_until(job, |j| j["state"] == "queued").await?;
    // The first rejection lasts until the node's next heartbeat.
    node.heartbeat(vec![]).await?;
    let second = start_job(&mut node).await?;
    node.events(vec![rejected(&second, RejectReason::DiskFull)])
        .await?;
    hub.api.job_until(job, |j| j["state"] == "queued").await?;
    // The second in a row waits 15 s as well: heartbeats alone do not bring the job back.
    for _ in 0..3 {
        node.heartbeat(vec![]).await?;
        node.no_command(Duration::from_millis(500)).await?;
    }
    let view = hub.api.job(job).await?;
    assert_eq!(view["waitingFor"]["reason"], "rejected", "{view}");
    assert_eq!(view["waitingFor"]["node"], "win-laptop", "{view}");
    assert_eq!(view["attempts"], 2, "{view}");
    // Once the wait has passed, the scheduler's periodic pass offers the job again
    // without another heartbeat.
    age_rejection(&hub, &second, 15_000)?;
    let third = start_job(&mut node).await?;
    assert_eq!(third.attempt.get(), 3);
    // The third in a row waits 30 s.
    node.events(vec![rejected(&third, RejectReason::DiskFull)])
        .await?;
    hub.api.job_until(job, |j| j["state"] == "queued").await?;
    node.heartbeat(vec![]).await?;
    age_rejection(&hub, &third, 15_000)?;
    node.no_command(Duration::from_millis(1500)).await?;
    age_rejection(&hub, &third, 15_000)?;
    let fourth = start_job(&mut node).await?;
    assert_eq!(fourth.attempt.get(), 4);
    // A rejection for a lasting reason ends the series (and here the job).
    node.events(vec![rejected(&fourth, RejectReason::PolicyDenied)])
        .await?;
    let view = hub.api.job_until(job, |j| j["state"] == "finished").await?;
    assert_eq!(view["outcome"], "infra_error");
    hub.shutdown().await
}

/// Sends a notice and waits for its ack: the hub has handled every frame sent before.
async fn sync(node: &mut FakeNode) -> TestResult {
    let seq = node.next_seq;
    node.next_seq += 1;
    node.send_raw_events(vec![(seq, notice("sync"))]).await?;
    Ok(())
}

fn phone(state: ResourceState) -> ResourceStatus {
    ResourceStatus {
        name: ResourceName::new("phone"),
        state,
        held_by: None,
        detail: None,
        locked: false,
        checked_at: Timestamp::now(),
    }
}

async fn phone_state(hub: &TestHub) -> TestResult<serde_json::Value> {
    let nodes: Vec<serde_json::Value> = hub.api.get("/api/v1/nodes").await?;
    Ok(nodes[0]["resources"][0]["state"].clone())
}

/// A heartbeat runs no probe commands: its `unknown` for a resource does not hide a
/// `busy` that a probe result reported since the previous heartbeat, and the next
/// heartbeat's does (protocol §8.1).
#[tokio::test]
async fn a_heartbeat_does_not_hide_a_newer_probe_result() -> TestResult {
    let hub = TestHub::start().await?;
    let mut node = hub.node("win-laptop", node_info(&["phone"])).await?;
    node.heartbeat_with(vec![], vec![phone(ResourceState::Unknown)])
        .await?;
    node.send(&NodeFrame::ProbeResult(ProbeResult {
        probe_id: 1,
        resources: vec![phone(ResourceState::Busy)],
        runtimes: vec![],
    }))
    .await?;
    node.heartbeat_with(vec![], vec![phone(ResourceState::Unknown)])
        .await?;
    sync(&mut node).await?;
    assert_eq!(phone_state(&hub).await?, "busy");
    // The job waits for the phone instead of being sent to a node that would reject it.
    let job = hub.api.dispatch_ok("phone-tester", "x").await?;
    let view = hub
        .api
        .job_until(job, |j| j["waitingFor"]["reason"] == "resource")
        .await?;
    assert_eq!(view["waitingFor"]["resource"], "phone", "{view}");
    node.no_command(Duration::from_millis(1500)).await?;
    // The next heartbeat no longer counts the probe as recent.
    node.heartbeat_with(vec![], vec![phone(ResourceState::Unknown)])
        .await?;
    let start = start_job(&mut node).await?;
    assert_eq!(start.job.get(), job);
    assert_eq!(phone_state(&hub).await?, "unknown");
    hub.shutdown().await
}

/// `stale_epoch`: the node knows a later attempt of the job. The job is offered to no
/// node until the hub has reconciled with that node; then it is assigned again (protocol
/// §7.3). A later attempt the node still runs is adopted instead
/// (`a_stale_epoch_rejection_lets_a_heartbeat_adopt`).
#[tokio::test]
async fn a_stale_epoch_rejection_waits_for_reconciliation() -> TestResult {
    let hub = TestHub::start().await?;
    let mut node = hub.node("win-laptop", node_info(&[])).await?;
    let mut other = hub.node("node-b", node_info(&[])).await?;

    // Nothing runs on the node: after reconciling, the job is assigned again.
    let job = hub.api.dispatch_ok("tester", "x").await?;
    let (first, mut owner, mut spare) = tokio::select! {
        start = start_job(&mut node) => (start?, node, other),
        start = start_job(&mut other) => (start?, other, node),
    };
    owner
        .events(vec![rejected(&first, RejectReason::StaleEpoch)])
        .await?;
    let view = hub.api.job_until(job, |j| j["state"] == "queued").await?;
    assert_eq!(view["lastRejection"]["reason"], "stale_epoch");
    // Not requeued: no node gets it, not even one that never rejected it.
    spare.heartbeat(vec![]).await?;
    spare.no_command(Duration::from_millis(500)).await?;
    owner.no_command(Duration::from_millis(300)).await?;
    let view = hub.api.job(job).await?;
    assert_eq!(view["waitingFor"]["reason"], "rejected", "{view}");
    owner.heartbeat(vec![]).await?;
    let second = tokio::select! {
        start = start_job(&mut owner) => start?,
        start = start_job(&mut spare) => start?,
    };
    assert_eq!(second.attempt.get(), 2);
    assert!(second.lease_epoch > first.lease_epoch);
    hub.shutdown().await
}

/// A node rejects a job with `stale_epoch` and reports, at its next heartbeat, an attempt
/// of it the hub does not know: the rejection is the sign of lost state that adoption
/// needs, here on a connection whose `authenticate` showed none (protocol §7.2).
#[tokio::test]
async fn a_stale_epoch_rejection_lets_a_heartbeat_adopt() -> TestResult {
    let hub = TestHub::start().await?;
    let token = hub.provision("win-laptop").await?;
    // The hub is past epoch 50, so what the node reports shows nothing.
    hub.write_db("UPDATE hub_counters SET next = 51 WHERE name = 'lease_epoch'")?;
    let mut spec = NodeSpec::new(token, node_info(&[]));
    spec.highest_lease_epoch = Some(50);
    let mut node = connect(&hub, spec).await?;
    assert!(node.welcome.accepts_new_work, "{:?}", node.welcome);

    let job = hub.api.dispatch_ok("tester", "x").await?;
    let first = start_job(&mut node).await?;
    assert!(first.lease_epoch > LeaseEpoch::new(50));
    node.events(vec![rejected(&first, RejectReason::StaleEpoch)])
        .await?;
    hub.api.job_until(job, |j| j["state"] == "queued").await?;
    // The attempt the node knows: within the epochs it reported in `authenticate`.
    let later = StartJob {
        attempt: AttemptNo::new(first.attempt.get() + 1),
        lease_epoch: LeaseEpoch::new(50),
        ..first.clone()
    };
    node.heartbeat(vec![running(&later, AttemptPhase::Running)])
        .await?;
    let view = hub.api.job_until(job, |j| j["state"] == "running").await?;
    assert_eq!(view["attempts"], later.attempt.get(), "{view}");
    assert_eq!(view["node"], "win-laptop", "{view}");
    node.no_command(Duration::from_millis(300)).await?;
    hub.shutdown().await
}

/// The next `collect`, skipping acks and settings.
async fn next_collect(node: &mut FakeNode) -> TestResult<Collect> {
    loop {
        match node.frame().await? {
            Some(HubFrame::Collect(collect)) => return Ok(collect),
            Some(HubFrame::Ack(_) | HubFrame::Config(_)) => {}
            other => return Err(format!("expected collect, got {other:?}").into()),
        }
    }
}

/// Connects the node of `node` again (a new connection of the same stream).
async fn reconnect(hub: &TestHub, node: FakeNode) -> TestResult<FakeNode> {
    let mut spec = node.spec.clone();
    spec.highest_seq = Some(node.next_seq - 1);
    spec.acked_seq = Some(node.next_seq - 1);
    let next_seq = node.next_seq;
    node.close().await?;
    let mut again = FakeNode::connect(&hub.hub.node_url(), spec)
        .await?
        .map_err(|r| format!("{r:?}"))?;
    again.next_seq = next_seq;
    Ok(again)
}

/// A message is sent once. When the connection breaks before the node said it has it, it has
/// failed: it is not sent again on the next connection, since it may not hold any more.
#[tokio::test]
async fn a_message_that_did_not_arrive_has_failed_and_is_not_sent_again() -> TestResult {
    let hub = TestHub::start().await?;
    let mut node = hub.node("win-laptop", node_info(&[])).await?;
    let job = hub.api.dispatch_ok("tester", "x").await?;
    let start = start_job(&mut node).await?;
    node.events(vec![accepted(&start), started(&start)]).await?;
    sync(&mut node).await?;
    let request = serde_json::json!({ "text": "Stop testing A3" });
    let path = format!("/api/v1/jobs/{job}/messages");
    let sending = hub.api.post(&path, &request);
    let connection = async {
        let HubFrame::Message(message) = node.command().await? else {
            return Err("expected the message".into());
        };
        assert_eq!(
            (message.job, message.text.as_str()),
            (start.job, "Stop testing A3")
        );
        let mut spec = node.spec.clone();
        spec.highest_seq = Some(node.next_seq - 1);
        spec.acked_seq = Some(node.next_seq - 1);
        spec.running = vec![running(&start, AttemptPhase::Running)];
        let next_seq = node.next_seq;
        node.close().await?;
        let mut again = connect(&hub, spec).await?;
        again.next_seq = next_seq;
        TestResult::Ok(again)
    };
    let (sent, again) = tokio::join!(sending, connection);
    let (status, sent) = sent?;
    assert_eq!(
        (status, &sent["state"]),
        (200, &serde_json::json!("failed")),
        "{sent}"
    );
    // Nothing but what the end of the job brings follows.
    let mut again = again?;
    again
        .events(vec![finished(
            &start,
            Outcome::Completed,
            ProcessEnd::Exited,
        )])
        .await?;
    assert!(matches!(again.command().await?, HubFrame::Collect(_)));
    hub.shutdown().await
}

/// Records that an artifact of `kind` arrived for the attempt.
fn artifact_arrived(hub: &TestHub, start: &StartJob, kind: &str) -> TestResult {
    let sha = format!("{:064x}", kind.len());
    hub.write_db(&format!(
        "INSERT OR IGNORE INTO blobs (sha256, size, created_at_ms) VALUES ('{sha}', 1, 1)"
    ))?;
    hub.write_db(&format!(
        "INSERT INTO artifacts (job, attempt, node, kind, name, sha256, size, created_at_ms)
         VALUES ({}, {}, 'win-laptop', '{kind}', '{kind}', '{sha}', 1, 1)",
        start.job.get(),
        start.attempt.get()
    ))?;
    Ok(())
}

/// The hub asks for the files of every attempt whose process ran, when it applies the
/// `job_finished`, and again on the next connection for those that have not arrived.
#[tokio::test]
async fn the_raw_output_is_collected_after_the_end() -> TestResult {
    let hub = TestHub::start().await?;
    let mut node = hub.node("win-laptop", node_info(&[])).await?;
    hub.api.dispatch_ok("tester", "x").await?;
    let start = start_job(&mut node).await?;
    node.events(vec![
        accepted(&start),
        started(&start),
        finished(&start, Outcome::Completed, ProcessEnd::Exited),
    ])
    .await?;
    let collect = next_collect(&mut node).await?;
    assert_eq!(collect.job, start.job);
    assert_eq!(collect.attempt, start.attempt);
    assert_eq!(collect.lease_epoch, start.lease_epoch);
    assert_eq!(collect.items, CollectItem::ALL.to_vec());
    // No artifact arrived: a new connection asks again.
    let mut again = reconnect(&hub, node).await?;
    let HubFrame::Collect(repeated) = again.command().await? else {
        return Err("expected collect again".into());
    };
    // Not for evidence: no result named any.
    assert_eq!(repeated.items, CollectItem::ALL[..3].to_vec());
    // The raw output arrived: only the other items are asked for.
    artifact_arrived(&hub, &start, "raw_output")?;
    let mut third = reconnect(&hub, again).await?;
    let HubFrame::Collect(rest) = third.command().await? else {
        return Err("expected collect of the rest".into());
    };
    assert_eq!(rest.items, vec![CollectItem::Transcript, CollectItem::Otel]);
    hub.shutdown().await
}

/// The hub never asks a node of protocol 1.0 for an item 1.0 does not define (`otel`),
/// neither when the attempt ends nor on a new connection (protocol §5.1).
#[tokio::test]
async fn a_node_of_1_0_never_receives_the_otel_collect_item() -> TestResult {
    let hub = TestHub::start().await?;
    let token = hub.provision("win-laptop").await?;
    let mut spec = NodeSpec::new(token, node_info(&[]));
    spec.protocol = qarig_protocol::node::ProtocolVersion::new(1, 0);
    let mut node = FakeNode::connect(&hub.hub.node_url(), spec)
        .await?
        .map_err(|r| format!("{r:?}"))?;
    hub.api.dispatch_ok("tester", "x").await?;
    let start = start_job(&mut node).await?;
    node.events(vec![
        accepted(&start),
        started(&start),
        finished(&start, Outcome::Completed, ProcessEnd::Exited),
    ])
    .await?;
    let older = vec![CollectItem::RawOutput, CollectItem::Transcript];
    assert_eq!(next_collect(&mut node).await?.items, older);
    let mut again = reconnect(&hub, node).await?;
    assert_eq!(next_collect(&mut again).await?.items, older);
    // Everything 1.0 defines arrived; the missing `otel` artifact is not asked for.
    artifact_arrived(&hub, &start, "raw_output")?;
    artifact_arrived(&hub, &start, "transcript")?;
    let mut third = reconnect(&hub, again).await?;
    third.no_command(Duration::from_millis(800)).await?;
    hub.shutdown().await
}

/// A job whose agent has skills goes only to a node whose runtime reports skills
/// (protocol 1.1): with a node of 1.0 alone the dispatch fails at once with requirement
/// `skills`; once a node that runs skills is connected the job goes to it, with the
/// skill's bundle, and never to the older node.
#[tokio::test]
async fn only_nodes_that_run_skills_get_jobs_with_skills() -> TestResult {
    let dir = tempfile::Builder::new().prefix("ch").tempdir()?;
    // Created user-only first, as `qarig init` does; the hub does not change the
    // access of a directory that already holds other files.
    qarig_platform::create_private_dir(&dir.path().join("home"))?;
    let skill = dir.path().join("home").join("skills").join("kit");
    std::fs::create_dir_all(&skill)?;
    std::fs::write(skill.join("SKILL.md"), "# Kit\n")?;
    let config = format!(
        "{}\n[agents.skilled]\nruntime = \"codex\"\npermissions = \"workspace-write\"\n\
         skills = [\"kit\"]\n",
        common::DEFAULT_CONFIG
    );
    let hub = TestHub::start_in(dir, &config).await?;
    let token = hub.provision("old-node").await?;
    let mut spec = NodeSpec::new(token, node_info(&[]));
    spec.protocol = qarig_protocol::node::ProtocolVersion::new(1, 0);
    let mut older = connect(&hub, spec).await?;
    let (status, body) = hub.api.dispatch("skilled", "x", json!({})).await?;
    assert_eq!(status, 422, "{body}");
    assert_eq!(body["code"], "unsatisfiable_requirements");
    assert_eq!(
        body["missing"],
        json!([{"requirement": "skills", "value": "kit", "nodesWithIt": []}])
    );

    let mut info = node_info(&[]);
    info.runtimes[0].capabilities = Some(qarig_protocol::node::RuntimeCapabilities {
        skills: true,
        ..Default::default()
    });
    let mut current = hub.node("new-node", info).await?;
    let job = hub.api.dispatch_ok("skilled", "x").await?;
    let start = start_job(&mut current).await?;
    assert_eq!(start.job.get(), job);
    assert_eq!(start.bundles.len(), 1);
    assert_eq!(
        start.bundles[0].sha256,
        start.agent.definition.skills[0].sha256
    );
    older.heartbeat(vec![]).await?;
    older.no_command(Duration::from_millis(500)).await?;
    hub.shutdown().await
}

/// A URL MCP server and a secret that no node lists in `mcpUrls` and `mcpSecrets` fail
/// at dispatch (`mcp_url`, `mcp_secret`); a node that lists them gets the job.
#[tokio::test]
async fn mcp_urls_and_secrets_no_node_lists_fail_at_dispatch() -> TestResult {
    let config = format!(
        "{}\n[agents.tracker]\nruntime = \"codex\"\npermissions = \"workspace-write\"\n\
         mcp = [\"issues\"]\n\n[mcp.issues]\nurl = \"https://issues.example.com/mcp\"\n\
         headers = {{ Authorization = \"Bearer ${{node:ISSUES_TOKEN}}\" }}\n",
        common::DEFAULT_CONFIG
    );
    let hub = TestHub::start_with(&config).await?;
    let _bare = hub.node("bare-node", node_info(&[])).await?;
    let (status, body) = hub.api.dispatch("tracker", "x", json!({})).await?;
    assert_eq!(status, 422, "{body}");
    assert_eq!(
        body["missing"],
        json!([
            {"requirement": "mcp_url", "value": "https://issues.example.com/mcp", "nodesWithIt": []},
            {"requirement": "mcp_secret", "value": "ISSUES_TOKEN", "nodesWithIt": []}
        ])
    );
    let mut info = node_info(&[]);
    info.mcp_urls = vec!["https://issues.example.com/".into()];
    info.mcp_secrets = vec!["ISSUES_TOKEN".into()];
    let mut listing = hub.node("listing-node", info).await?;
    let job = hub.api.dispatch_ok("tracker", "x").await?;
    assert_eq!(start_job(&mut listing).await?.job.get(), job);
    hub.shutdown().await
}

#[tokio::test]
async fn a_lasting_rejection_moves_the_job_to_another_node() -> TestResult {
    let hub = TestHub::start().await?;
    let mut a = hub.node("node-a", node_info(&[])).await?;
    let job = hub.api.dispatch_ok("tester", "x").await?;
    let start = start_job(&mut a).await?;
    let mut b = hub.node("node-b", node_info(&[])).await?;
    a.events(vec![rejected(&start, RejectReason::RuntimeNotLoggedIn)])
        .await?;
    let moved = start_job(&mut b).await?;
    assert_eq!(moved.job.get(), job);
    assert_eq!(moved.attempt.get(), 2);
    a.heartbeat(vec![]).await?;
    a.no_command(Duration::from_millis(300)).await?;
    hub.shutdown().await
}

#[tokio::test]
async fn a_stop_before_accept_ends_as_stopped() -> TestResult {
    let hub = TestHub::start().await?;
    let mut node = hub.node("win-laptop", node_info(&[])).await?;
    // The node is told to stop while preparing and reports stopped, not_started.
    let job = hub.api.dispatch_ok("tester", "x").await?;
    let start = start_job(&mut node).await?;
    hub.api
        .post(&format!("/api/v1/jobs/{job}/stop"), &json!({}))
        .await?;
    let HubFrame::StopJob(stop) = node.command().await? else {
        return Err("expected stop_job".into());
    };
    assert_eq!(stop.reason, StopReason::Requested);
    node.events(vec![finished(
        &start,
        Outcome::Stopped,
        ProcessEnd::NotStarted,
    )])
    .await?;
    let view = hub.api.job_until(job, |j| j["state"] == "finished").await?;
    assert_eq!(view["outcome"], "stopped");

    // A stop when start_job was lost: the node reconnects without the attempt.
    let job = hub.api.dispatch_ok("tester", "y").await?;
    let start = start_job(&mut node).await?;
    let mut spec = node.spec.clone();
    spec.generation = qarig_protocol::ids::Generation::new(2);
    spec.highest_seq = Some(node.next_seq - 1);
    spec.acked_seq = Some(node.next_seq - 1);
    node.close().await?;
    hub.api
        .post(&format!("/api/v1/jobs/{job}/stop"), &json!({}))
        .await?;
    let mut again = FakeNode::connect(&hub.hub.node_url(), spec)
        .await?
        .map_err(|r| format!("{r:?}"))?;
    let view = hub.api.job_until(job, |j| j["state"] == "finished").await?;
    assert_eq!(view["outcome"], "stopped");
    // A job_accepted that arrives afterwards is answered with lease_revoked.
    again.events(vec![accepted(&start)]).await?;
    let HubFrame::StopJob(revoke) = again.command().await? else {
        return Err("expected stop_job".into());
    };
    assert_eq!(revoke.reason, StopReason::LeaseRevoked);
    hub.shutdown().await
}

#[tokio::test]
async fn attempts_are_lost_after_the_node_stays_offline() -> TestResult {
    let config = format!("{}\n[hub]\nlost_after_s = 1\n", common::DEFAULT_CONFIG);
    let hub = TestHub::start_with(&config).await?;
    let mut node = hub.node("win-laptop", node_info(&[])).await?;
    let job = hub.api.dispatch_ok("tester", "x").await?;
    let start = start_job(&mut node).await?;
    let acked = node.events(vec![accepted(&start), started(&start)]).await?;
    let spec = node.spec.clone();
    node.close().await?;
    let view = hub.api.job_until(job, |j| j["state"] == "finished").await?;
    assert_eq!(view["outcome"], "lost");

    // The node comes back, still running the attempt: it is told to stop, and its
    // later report is recorded without changing the outcome.
    let mut back_spec = spec;
    back_spec.generation = qarig_protocol::ids::Generation::new(2);
    back_spec.highest_seq = Some(acked);
    back_spec.acked_seq = Some(acked);
    back_spec.running = vec![running(&start, AttemptPhase::Running)];
    let mut back = FakeNode::connect(&hub.hub.node_url(), back_spec)
        .await?
        .map_err(|r| format!("{r:?}"))?;
    assert_eq!(back.welcome.last_acked_seq, Some(Seq::new(acked)));
    let HubFrame::StopJob(stop) = back.command().await? else {
        return Err("expected stop_job".into());
    };
    assert_eq!(stop.reason, StopReason::LeaseRevoked);
    back.events(vec![finished(
        &start,
        Outcome::Completed,
        ProcessEnd::Exited,
    )])
    .await?;
    let view = hub
        .api
        .job_until(job, |j| j["nodeOutcome"] == "completed")
        .await?;
    assert_eq!(view["outcome"], "lost");
    hub.shutdown().await
}

/// A stop the node never saw, of an attempt it may have accepted while unreachable:
/// when the node stays offline, the attempt is `lost`, never `stopped` (which promises
/// the job did not run).
#[tokio::test]
async fn an_unacknowledged_stop_on_an_offline_node_ends_lost() -> TestResult {
    let config = format!("{}\n[hub]\nlost_after_s = 1\n", common::DEFAULT_CONFIG);
    let hub = TestHub::start_with(&config).await?;
    let mut node = hub.node("win-laptop", node_info(&[])).await?;
    let job = hub.api.dispatch_ok("tester", "x").await?;
    let _start = start_job(&mut node).await?;
    // The node received start_job, but its job_accepted never reaches the hub.
    node.close().await?;
    let (status, answer) = hub
        .api
        .post(&format!("/api/v1/jobs/{job}/stop"), &serde_json::json!({}))
        .await?;
    assert_eq!(status, 200, "{answer}");
    let view = hub.api.job_until(job, |j| j["state"] == "finished").await?;
    assert_eq!(view["outcome"], "lost", "{view}");
    hub.shutdown().await
}

/// Counters near the integer limit would overflow the hub's job and lease epoch
/// counters: refused as a protocol error, and the hub keeps dispatching.
#[tokio::test]
async fn oversized_counters_are_refused_and_dispatch_goes_on() -> TestResult {
    let hub = TestHub::start().await?;
    let token = hub.provision("win-laptop").await?;
    let mut spec = NodeSpec::new(token.clone(), node_info(&[]));
    spec.highest_lease_epoch = Some(i64::MAX as u64 - 1);
    spec.highest_job_id = Some(i64::MAX as u64 - 1);
    let refused = FakeNode::connect(&hub.hub.node_url(), spec).await?;
    let Err(rejected) = refused else {
        return Err("the node was accepted".into());
    };
    assert_eq!(rejected.code, RejectCode::ProtocolError, "{rejected:?}");
    let mut node = FakeNode::connect(&hub.hub.node_url(), NodeSpec::new(token, node_info(&[])))
        .await?
        .map_err(|r| format!("{r:?}"))?;
    let job = hub.api.dispatch_ok("tester", "x").await?;
    let start = start_job(&mut node).await?;
    assert_eq!(start.job.get(), job);
    hub.shutdown().await
}

/// A crashed hub (the tests' stand-in for a killed process) ends node connections
/// without `hub_shutting_down` and records nothing about them; a graceful shutdown says
/// goodbye.
#[tokio::test]
async fn a_crashed_hub_ends_connections_without_a_goodbye() -> TestResult {
    let hub = TestHub::start().await?;
    let mut node = hub.node("win-laptop", node_info(&[])).await?;
    let db = hub.data_dir().join("qarig.db");
    let TestHub {
        hub: handle, dir, ..
    } = hub;
    handle.crash();
    if let Ok(frame) = node.command().await {
        return Err(format!("the crashed hub sent {frame:?}").into());
    }
    let conn =
        rusqlite::Connection::open_with_flags(&db, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let online: Option<i64> = conn.query_row(
        "SELECT online_since_ms FROM nodes WHERE name = 'win-laptop'",
        [],
        |r| r.get(0),
    )?;
    assert!(online.is_some(), "a killed hub records no disconnection");
    drop(conn);
    drop(dir);
    Ok(())
}

#[tokio::test]
async fn a_restored_hub_notices_from_authenticate_values() -> TestResult {
    let hub = TestHub::start().await?;
    let token = hub.provision("win-laptop").await?;
    let mut spec = NodeSpec::new(token, node_info(&[]));
    spec.highest_seq = Some(12);
    spec.acked_seq = Some(10);
    spec.highest_lease_epoch = Some(100);
    spec.highest_job_id = Some(50);
    let instance_before: String = hub.db()?.query_row(
        "SELECT value FROM hub_meta WHERE key = 'instance_id'",
        [],
        |r| r.get(0),
    )?;
    let mut node = FakeNode::connect(&hub.hub.node_url(), spec)
        .await?
        .map_err(|r| format!("{r:?}"))?;
    assert!(!node.welcome.accepts_new_work);
    assert_eq!(node.welcome.paused_reason, Some(PauseReason::Reconciling));
    assert_eq!(node.welcome.last_acked_seq, Some(Seq::new(10)));
    let gap: (i64, i64) =
        hub.db()?
            .query_row("SELECT from_seq, to_seq FROM node_stream_gaps", [], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })?;
    assert_eq!(gap, (1, 10));
    let instance_after: String = hub.db()?.query_row(
        "SELECT value FROM hub_meta WHERE key = 'instance_id'",
        [],
        |r| r.get(0),
    )?;
    assert_ne!(instance_before, instance_after);
    // Once the backlog (11, 12) is in, the node may take work again.
    node.send_raw_events(vec![(11, notice("k")), (12, notice("l"))])
        .await?;
    let config = loop {
        match node.frame().await? {
            Some(HubFrame::Config(c)) => break c,
            Some(_) => {}
            None => return Err("closed".into()),
        }
    };
    assert!(config.accepts_new_work);
    let job = hub.api.dispatch_ok("tester", "x").await?;
    assert_eq!(job, 51, "job ids continue above what the node reported");
    let start = start_job(&mut node).await?;
    assert!(start.lease_epoch > LeaseEpoch::new(100));
    hub.shutdown().await
}

/// An attempt of `job` that a node reports and the hub does not know, as after a restore
/// from a backup in which the job was still queued.
fn stray(job: u64, attempt: u32, epoch: u64) -> TestResult<StartJob> {
    Ok(StartJob {
        job: JobId::new(job),
        task: qarig_protocol::ids::TaskId::new("t"),
        attempt: AttemptNo::new(attempt),
        lease_epoch: LeaseEpoch::new(epoch),
        job_key: None,
        agent: serde_json::from_value(start_template())?,
        workspace: qarig_protocol::domain::WorkspaceSpec::Directory {
            path: "/work".into(),
        },
        prompt: String::new(),
        checks: vec![],
        bundles: vec![],
        resources: vec![],
        timeout_s: None,
        question_wait_s: None,
        continues: None,
        code: None,
        files: vec![],
    })
}

/// A hub whose node `win-laptop` connected once with `first` (recording its information,
/// so that dispatch accepts jobs for it) and is offline, and a job of `agent` queued
/// meanwhile, before the hub's latest start: a hub that finds it lost state counts such jobs
/// as from before the restore. Returns the node's first spec, for connecting again as the same instance.
async fn queued_job_and_offline_node(
    agent: &str,
    first: NodeSpec,
) -> TestResult<(TestHub, NodeSpec, u64)> {
    let hub = TestHub::start().await?;
    let token = hub.provision("win-laptop").await?;
    let first = NodeSpec { token, ..first };
    connect(&hub, first.clone()).await?.close().await?;
    let job = hub.api.dispatch_ok(agent, "x").await?;
    let hub = hub.restart(common::DEFAULT_CONFIG).await?;
    Ok((hub, first, job))
}

/// A placeholder token for [`queued_job_and_offline_node`], which provisions the real
/// one.
fn any_token() -> TestResult<NodeToken> {
    Ok(format!("qnode1.0123456789abcdef.{}", "0".repeat(64)).parse()?)
}

/// Every precondition holds: the node's `authenticate` shows that the hub lost state (a
/// lease epoch above its counter), it meets the job's requirements, and the attempt's
/// epoch is not above the one it reported. The attempt of a job that does not exist is
/// revoked.
#[tokio::test]
async fn an_unknown_attempt_of_a_queued_job_is_adopted() -> TestResult {
    let first = NodeSpec::new(any_token()?, node_info(&[]));
    let (hub, first, job) = queued_job_and_offline_node("tester", first).await?;
    let stray = stray(job, 3, 40)?;
    let other = StartJob {
        job: JobId::new(777),
        ..stray.clone()
    };
    let mut spec = NodeSpec::new(first.token.clone(), node_info(&[]));
    spec.highest_lease_epoch = Some(40);
    spec.running = vec![
        running(&stray, AttemptPhase::Running),
        RunningAttempt {
            lease_epoch: LeaseEpoch::new(39),
            ..running(&other, AttemptPhase::Running)
        },
    ];
    let mut node = connect(&hub, spec).await?;
    let stop = stop_job(&mut node).await?;
    assert_eq!(stop.job.get(), 777);
    assert_eq!(stop.reason, StopReason::LeaseRevoked);
    let view = hub.api.job_until(job, |j| j["state"] == "running").await?;
    assert_eq!(view["attempts"], 3);
    hub.shutdown().await
}

/// Without a sign that the hub lost state at this connection (no `authenticate` value
/// beyond its records, the same node instance, no `stale_epoch` rejection), an unknown
/// attempt is revoked even when everything else holds, and the job is assigned afresh.
#[tokio::test]
async fn an_unknown_attempt_is_not_adopted_without_a_sign_of_lost_state() -> TestResult {
    let first = NodeSpec::new(any_token()?, node_info(&[]));
    let (hub, mut first, job) = queued_job_and_offline_node("tester", first).await?;
    hub.write_db("UPDATE hub_counters SET next = 51 WHERE name = 'lease_epoch'")?;
    first.highest_lease_epoch = Some(50);
    let stray = stray(job, 3, 40)?;
    let mut spec = first;
    spec.running = vec![running(&stray, AttemptPhase::Running)];
    let mut node = connect(&hub, spec).await?;
    assert!(node.welcome.accepts_new_work, "{:?}", node.welcome);
    let stop = stop_job(&mut node).await?;
    assert_eq!(
        (stop.job.get(), stop.lease_epoch.get(), stop.reason),
        (job, 40, StopReason::LeaseRevoked)
    );
    let start = start_job(&mut node).await?;
    assert_eq!((start.job.get(), start.attempt.get()), (job, 1));
    assert!(start.lease_epoch > LeaseEpoch::new(50));
    hub.shutdown().await
}

/// A node that does not meet the job's lasting requirements (here it no longer has the
/// phone the job needs) does not get the job by reporting an attempt of it, even after
/// showing that the hub lost state; the job is from before the restore and ends as `lost`.
#[tokio::test]
async fn an_unknown_attempt_is_not_adopted_by_a_node_without_the_job_requirements() -> TestResult {
    let first = NodeSpec::new(any_token()?, node_info(&["phone"]));
    let (hub, first, job) = queued_job_and_offline_node("phone-tester", first).await?;
    let stray = stray(job, 3, 40)?;
    let mut spec = first;
    spec.info = node_info(&[]);
    spec.highest_lease_epoch = Some(40);
    spec.running = vec![running(&stray, AttemptPhase::Running)];
    let mut node = connect(&hub, spec).await?;
    assert_eq!(node.welcome.paused_reason, Some(PauseReason::Reconciling));
    let stop = stop_job(&mut node).await?;
    assert_eq!(
        (stop.job.get(), stop.lease_epoch.get(), stop.reason),
        (job, 40, StopReason::LeaseRevoked)
    );
    let view = hub.api.job_until(job, |j| j["state"] == "finished").await?;
    assert_eq!(view["outcome"], "lost", "{view}");
    assert_eq!(view["attempts"], 0, "{view}");
    node.no_command(Duration::from_millis(300)).await?;
    hub.shutdown().await
}

/// An attempt whose lease epoch is above the `highestLeaseEpoch` the node reported in
/// this connection's `authenticate` is revoked, even after the node showed that the hub
/// lost state; the job is from before the restore and ends as `lost`.
#[tokio::test]
async fn an_unknown_attempt_above_the_reported_highest_epoch_is_not_adopted() -> TestResult {
    let first = NodeSpec::new(any_token()?, node_info(&[]));
    let (hub, first, job) = queued_job_and_offline_node("tester", first).await?;
    let stray = stray(job, 3, 45)?;
    let mut spec = first;
    spec.highest_lease_epoch = Some(40);
    spec.running = vec![running(&stray, AttemptPhase::Running)];
    let mut node = connect(&hub, spec).await?;
    assert_eq!(node.welcome.paused_reason, Some(PauseReason::Reconciling));
    let stop = stop_job(&mut node).await?;
    assert_eq!(
        (stop.job.get(), stop.lease_epoch.get(), stop.reason),
        (job, 45, StopReason::LeaseRevoked)
    );
    let view = hub.api.job_until(job, |j| j["state"] == "finished").await?;
    assert_eq!(view["outcome"], "lost", "{view}");
    assert_eq!(view["attempts"], 0, "{view}");
    hub.shutdown().await
}

/// What the board snapshot says about the hub's pause.
async fn hub_paused(hub: &TestHub) -> TestResult<serde_json::Value> {
    let board: serde_json::Value = hub.api.get("/api/v1/board").await?;
    Ok(board["hubPaused"].clone())
}

/// Asserts that every node shows that it takes no new work because the hub reconciles.
async fn every_node_paused(hub: &TestHub) -> TestResult {
    let nodes: Vec<serde_json::Value> = hub.api.get("/api/v1/nodes").await?;
    assert!(!nodes.is_empty());
    for node in &nodes {
        assert_eq!(node["pausedReason"], "reconciling", "{node}");
        assert_eq!(node["acceptsNewWork"], false, "{node}");
    }
    Ok(())
}

/// Two nodes, `node-b` preferred, so that a job goes to `node-b` once the pause ends.
fn two_nodes_config(extra: &str) -> String {
    format!(
        "{}\n[nodes.node-b]\npriority = 10\n{extra}",
        common::DEFAULT_CONFIG
    )
}

/// Once a node shows that the hub lost state (a restore from a backup), the hub assigns
/// no new work to any node until it has reconciled with that node, also across a restart
/// of the hub: that node may still run jobs that are queued in the restored records
/// (protocol §7.1).
#[tokio::test]
async fn lost_state_pauses_new_work_on_every_node_until_reconciled() -> TestResult {
    let config = two_nodes_config("");
    let hub = TestHub::start_with(&config).await?;
    let mut b = hub.node("node-b", node_info(&[])).await?;
    let b_spec = b.spec.clone();
    // node-a shows the loss and still has events 11 and 12 to send: not reconciled yet.
    let token = hub.provision("node-a").await?;
    let mut a_spec = NodeSpec::new(token, node_info(&[]));
    a_spec.highest_seq = Some(12);
    a_spec.acked_seq = Some(10);
    a_spec.highest_lease_epoch = Some(100);
    let a = connect(&hub, a_spec.clone()).await?;
    assert_eq!(a.welcome.paused_reason, Some(PauseReason::Reconciling));

    let job = hub.api.dispatch_ok("tester", "x").await?;
    b.heartbeat(vec![]).await?;
    b.no_command(Duration::from_millis(500)).await?;
    assert_eq!(hub_paused(&hub).await?["nodes"], json!(["node-a"]));
    every_node_paused(&hub).await?;

    // The pause is stored: a restarted hub keeps it.
    drop((a, b));
    let TestHub {
        hub: handle, dir, ..
    } = hub;
    handle.shutdown().await?;
    let hub = TestHub::start_in(dir, &config).await?;
    assert_eq!(hub_paused(&hub).await?["nodes"], json!(["node-a"]));
    let mut b = connect(&hub, b_spec).await?;
    b.heartbeat(vec![]).await?;
    b.no_command(Duration::from_millis(500)).await?;
    every_node_paused(&hub).await?;

    // node-a comes back without showing anything new; once its backlog is in, the hub
    // has reconciled with it and node-b gets the job.
    let mut a = connect(&hub, a_spec).await?;
    b.no_command(Duration::from_millis(300)).await?;
    a.send_raw_events(vec![(11, notice("k")), (12, notice("l"))])
        .await?;
    let start = start_job(&mut b).await?;
    assert_eq!(start.job.get(), job);
    assert!(hub_paused(&hub).await?.is_null());
    let nodes: Vec<serde_json::Value> = hub.api.get("/api/v1/nodes").await?;
    assert!(
        nodes.iter().all(|n| n["pausedReason"].is_null()),
        "{nodes:?}"
    );
    hub.shutdown().await
}

/// When the database fails at the moment the hub has reconciled with the node that showed
/// the loss, the pause does not outlast the failure: the node's next heartbeat reconciles
/// again and ends it, without a reconnect.
#[tokio::test]
async fn a_failed_end_of_reconciliation_is_repeated_at_the_next_heartbeat() -> TestResult {
    let hub = TestHub::start_with(&two_nodes_config("")).await?;
    let mut b = hub.node("node-b", node_info(&[])).await?;
    let token = hub.provision("node-a").await?;
    let mut a_spec = NodeSpec::new(token, node_info(&[]));
    a_spec.highest_seq = Some(1);
    a_spec.highest_lease_epoch = Some(100);
    let mut a = connect(&hub, a_spec).await?;
    assert_eq!(a.welcome.paused_reason, Some(PauseReason::Reconciling));
    let job = hub.api.dispatch_ok("tester", "x").await?;
    hub.write_db(
        "CREATE TRIGGER full_disk BEFORE DELETE ON hub_meta
         BEGIN SELECT RAISE(ABORT, 'disk full'); END",
    )?;
    a.send_raw_events(vec![(1, notice("k"))]).await?;
    a.heartbeat(vec![]).await?;
    b.no_command(Duration::from_millis(500)).await?;
    assert_eq!(hub_paused(&hub).await?["nodes"], json!(["node-a"]));

    hub.write_db("DROP TRIGGER full_disk")?;
    a.heartbeat(vec![]).await?;
    assert_eq!(start_job(&mut b).await?.job.get(), job);
    assert!(hub_paused(&hub).await?.is_null());
    hub.shutdown().await
}

/// A node that showed the loss and reconnects before its backlog was in still counts as
/// having shown it, though its new `authenticate` shows nothing new: the hub adopts the
/// attempt it reports for a job queued in the restored records instead of revoking it, and
/// the job does not go to another node when the pause ends.
#[tokio::test]
async fn a_node_reconnecting_before_reconciliation_keeps_its_sign_of_lost_state() -> TestResult {
    let config = two_nodes_config("");
    let hub = TestHub::start_with(&config).await?;
    // The hub knows node-a; then a job is queued while no node is online.
    let a = hub.node("node-a", node_info(&[])).await?;
    let mut a_spec = a.spec.clone();
    a.close().await?;
    let held = hub.api.dispatch_ok("tester", "held").await?;
    let hub = hub.restart(&config).await?;
    let unknown = unknown_attempt(held);
    // node-a shows that the hub lost state: it ran `held` under an epoch the hub never
    // handed out, and has two events the hub has not received.
    a_spec.highest_seq = Some(2);
    a_spec.highest_lease_epoch = Some(100);
    a_spec.running = vec![unknown];
    let a = connect(&hub, a_spec.clone()).await?;
    assert_eq!(a.welcome.paused_reason, Some(PauseReason::Reconciling));
    // Gone before its backlog was in.
    a.close().await?;
    let mut b = hub.node("node-b", node_info(&[])).await?;
    // It comes back: the hub raised its records at the first connection, so this
    // `authenticate` shows no loss of its own.
    let mut a = connect(&hub, a_spec).await?;
    a.send_raw_events(vec![(1, notice("k")), (2, notice("l"))])
        .await?;
    a.no_command(Duration::from_millis(500)).await?;
    b.heartbeat(vec![]).await?;
    b.no_command(Duration::from_millis(500)).await?;
    let view = hub.api.job(held).await?;
    assert_eq!(view["state"], "running", "{view}");
    assert!(hub_paused(&hub).await?.is_null());
    hub.shutdown().await
}

/// A node that showed the loss and then stays offline beyond `lost_after_s` no longer
/// holds up new work: its running attempts end as `lost` (never assigned again), also the
/// one the hub did not know because it is queued in the restored records, and the pause
/// ends.
#[tokio::test]
async fn the_pause_ends_when_the_node_that_showed_the_loss_is_lost() -> TestResult {
    let config = two_nodes_config("\n[hub]\nlost_after_s = 1\n");
    let hub = TestHub::start_with(&config).await?;
    // node-a runs a job the hub knows.
    let mut a = hub.node("node-a", node_info(&[])).await?;
    let known = hub.api.dispatch_ok("tester", "known").await?;
    let first = start_job(&mut a).await?;
    let acked = a.events(vec![accepted(&first), started(&first)]).await?;
    let mut spec = a.spec.clone();
    a.close().await?;
    // A job queued in the hub's records that node-a runs under an epoch the hub never
    // handed out (the hub lost it).
    let held = hub.api.dispatch_ok("tester", "held").await?;
    let hub = hub.restart(&config).await?;
    let unknown = unknown_attempt(held);
    // It comes back showing that the hub lost state, with a backlog it never sends.
    spec.highest_seq = Some(acked + 2);
    spec.acked_seq = Some(acked);
    spec.highest_lease_epoch = Some(100);
    spec.running = vec![running(&first, AttemptPhase::Running), unknown];
    let a = connect(&hub, spec).await?;
    assert_eq!(a.welcome.paused_reason, Some(PauseReason::Reconciling));
    let mut b = hub.node("node-b", node_info(&[])).await?;
    let job = hub.api.dispatch_ok("tester", "x").await?;
    b.heartbeat(vec![]).await?;
    b.no_command(Duration::from_millis(300)).await?;
    assert_eq!(hub_paused(&hub).await?["nodes"], json!(["node-a"]));

    // node-a goes away for good.
    a.close().await?;
    let start = start_job(&mut b).await?;
    assert_eq!(start.job.get(), job);
    let view = hub.api.job(known).await?;
    assert_eq!(view["outcome"], "lost", "{view}");
    // The job node-a reported but the hub did not know ends as lost too, rather than
    // going to node-b while node-a may still run it.
    let view = hub.api.job(held).await?;
    assert_eq!(view["outcome"], "lost", "{view}");
    b.no_command(Duration::from_millis(500)).await?;
    assert!(hub_paused(&hub).await?.is_null());
    hub.shutdown().await
}

/// An attempt of `job` under lease epoch 50, which a hub that lost state never handed
/// out.
fn unknown_attempt(job: u64) -> RunningAttempt {
    RunningAttempt {
        job: JobId::new(job),
        attempt: AttemptNo::new(1),
        lease_epoch: LeaseEpoch::new(50),
        job_key: None,
        phase: AttemptPhase::Running,
        process: None,
        session_id: None,
        stop_requested: false,
    }
}

/// Waits until the hub no longer pauses new work.
async fn pause_ended(hub: &TestHub) -> TestResult {
    common::eventually(|| async { Ok(hub_paused(hub).await?.is_null().then_some(())) }).await
}

/// A node that showed the loss and was disabled before it was declared gone still has the
/// attempt it reported recorded and ended as `lost`: being disabled now says nothing about
/// whether it still runs the attempt, so its job must not go to another node.
#[tokio::test]
async fn a_disabled_node_that_showed_the_loss_still_has_its_attempts_end_lost() -> TestResult {
    let config = two_nodes_config("\n[hub]\nlost_after_s = 1\n");
    let hub = TestHub::start_with(&config).await?;
    let a = hub.node("node-a", node_info(&[])).await?;
    let mut spec = a.spec.clone();
    a.close().await?;
    let held = hub.api.dispatch_ok("tester", "held").await?;
    let hub = hub.restart(&config).await?;
    // node-a comes back showing that the hub lost state, runs `held`, and never sends its
    // backlog.
    spec.highest_seq = Some(2);
    spec.highest_lease_epoch = Some(100);
    spec.running = vec![unknown_attempt(held)];
    let a = connect(&hub, spec).await?;
    assert_eq!(a.welcome.paused_reason, Some(PauseReason::Reconciling));
    let mut b = hub.node("node-b", node_info(&[])).await?;
    // An operator disables node-a; then it goes away for good.
    let disabled = hub.write_db("UPDATE nodes SET enabled = 0 WHERE name = 'node-a'")?;
    assert_eq!(disabled, 1);
    a.close().await?;
    pause_ended(&hub).await?;
    let view = hub.api.job(held).await?;
    assert_eq!(view["outcome"], "lost", "{view}");
    b.heartbeat(vec![]).await?;
    b.no_command(Duration::from_millis(500)).await?;
    hub.shutdown().await
}

/// Likewise when the label the job asks for moved from that node to another in the hub's
/// configuration across a restart: labels steer where the scheduler sends jobs, not what
/// a node that took one may still run.
#[tokio::test]
async fn a_node_that_lost_a_label_and_showed_the_loss_still_has_its_attempts_end_lost() -> TestResult
{
    let agent = "[agents.lab-tester]\nruntime = \"codex\"\npermissions = \"workspace-write\"\n\
                 requires = { labels = [\"lab\"] }\n";
    let before = format!(
        "{}\n{agent}\n[nodes.node-a]\nlabels = [\"lab\"]\n",
        common::DEFAULT_CONFIG
    );
    let hub = TestHub::start_with(&before).await?;
    let a = hub.node("node-a", node_info(&[])).await?;
    let mut spec = a.spec.clone();
    a.close().await?;
    let held = hub.api.dispatch_ok("lab-tester", "held").await?;
    let hub = hub.restart(&before).await?;
    spec.highest_seq = Some(2);
    spec.highest_lease_epoch = Some(100);
    spec.running = vec![unknown_attempt(held)];
    let a = connect(&hub, spec).await?;
    assert_eq!(a.welcome.paused_reason, Some(PauseReason::Reconciling));
    a.close().await?;
    // The label moves to node-b; node-a never comes back.
    let after = format!(
        "{}\n{agent}\n[nodes.node-b]\nlabels = [\"lab\"]\n\n[hub]\nlost_after_s = 1\n",
        common::DEFAULT_CONFIG
    );
    let TestHub {
        hub: handle, dir, ..
    } = hub;
    handle.shutdown().await?;
    let hub = TestHub::start_in(dir, &after).await?;
    let mut b = hub.node("node-b", node_info(&[])).await?;
    pause_ended(&hub).await?;
    let view = hub.api.job(held).await?;
    assert_eq!(view["outcome"], "lost", "{view}");
    b.heartbeat(vec![]).await?;
    b.no_command(Duration::from_millis(500)).await?;
    hub.shutdown().await
}

fn start_template() -> serde_json::Value {
    json!({
        "name": "tester",
        "hash": "0".repeat(64),
        "definition": {"runtime": "codex", "model": null, "effort": null, "instructions": null, "skills": [],
                       "mcp": {}, "permissions": "read-only", "requires": {}, "verdict": "none"}
    })
}

#[tokio::test]
async fn an_incompatible_node_uploads_but_gets_no_work() -> TestResult {
    let hub = TestHub::start().await?;
    let token = hub.provision("win-laptop").await?;
    let mut spec = NodeSpec::new(token, node_info(&[]));
    spec.protocol = qarig_protocol::node::ProtocolVersion::new(2, 0);
    let mut node = FakeNode::connect(&hub.hub.node_url(), spec)
        .await?
        .map_err(|r| format!("{r:?}"))?;
    assert_eq!(node.welcome.protocol, None);
    assert_eq!(
        node.welcome.paused_reason,
        Some(PauseReason::IncompatibleVersion)
    );
    assert_eq!(node.send_raw_events(vec![(1, notice("x"))]).await?, 1);
    assert_eq!(hub.count("SELECT applied FROM node_events")?, 0);
    hub.api.dispatch_ok("tester", "x").await?;
    node.no_command(Duration::from_millis(1200)).await?;
    let _ = InstanceId::new_random();
    hub.shutdown().await
}

/// A stalled upload (a half-open tunnel) holds up nothing but its own blob.
#[tokio::test]
async fn a_stalled_upload_does_not_hold_up_other_blobs() -> TestResult {
    use tokio::io::AsyncWriteExt;

    let hub = TestHub::start().await?;
    let mut node = hub.node("win-laptop", node_info(&[])).await?;
    hub.api.dispatch_ok("tester", "x").await?;
    let start = start_job(&mut node).await?;
    let token = node.welcome.blob_token.to_hex();
    let addr = hub.hub.node_addr();
    let query = |sha: &str, size: usize| {
        format!(
            "/v1/blobs/{sha}?job={}&attempt={}&leaseEpoch={}&kind=raw_output&offset=0&size={size}",
            start.job.get(),
            start.attempt.get(),
            start.lease_epoch.get()
        )
    };
    // Announces 100 bytes, sends 5 and then nothing.
    let stalled_sha = qarig_protocol::Sha256Digest::of(b"stalled").to_hex();
    let mut stalled = tokio::net::TcpStream::connect(addr).await?;
    stalled
        .write_all(
            format!(
                "PUT {} HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {token}\r\nContent-Length: 100\r\n\r\nhello",
                query(&stalled_sha, 100)
            )
            .as_bytes(),
        )
        .await?;
    stalled.flush().await?;
    tokio::time::sleep(Duration::from_millis(300)).await;

    let data = b"another blob".to_vec();
    let sha = qarig_protocol::Sha256Digest::of(&data).to_hex();
    let other = tokio::time::timeout(
        Duration::from_secs(10),
        reqwest::Client::new()
            .put(format!("http://{addr}{}", query(&sha, data.len())))
            .bearer_auth(&token)
            .body(data.clone())
            .send(),
    )
    .await
    .map_err(|_| "the second upload waited for the stalled one")??;
    let done: serde_json::Value = other.json().await?;
    assert_eq!(done["state"], "complete", "{done}");
    drop(stalled);
    hub.shutdown().await
}

#[tokio::test]
async fn the_blob_endpoint_checks_ownership_offsets_and_digests() -> TestResult {
    let hub = TestHub::start().await?;
    let mut node = hub.node("win-laptop", node_info(&[])).await?;
    hub.api.dispatch_ok("tester", "x").await?;
    let start = start_job(&mut node).await?;
    let token = node.welcome.blob_token.to_hex();
    let base = format!("http://{}/v1/blobs", hub.hub.node_addr());
    let client = reqwest::Client::new();
    let data = b"hello raw archive".to_vec();
    let sha = qarig_protocol::Sha256Digest::of(&data).to_hex();
    let query = |offset: usize, epoch: u64| {
        format!(
            "{base}/{sha}?job={}&attempt={}&leaseEpoch={epoch}&kind=raw_output&offset={offset}&size={}",
            start.job.get(),
            start.attempt.get(),
            data.len()
        )
    };
    let status = client.get(format!("{base}/{sha}/status")).send().await?;
    assert_eq!(status.status(), 401);
    let missing: BlobStatus = client
        .get(format!("{base}/{sha}/status"))
        .bearer_auth(&token)
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(serde_json::to_value(missing.state)?, "missing");
    let wrong_attempt = client
        .put(query(0, start.lease_epoch.get() + 1))
        .bearer_auth(&token)
        .body(data[..5].to_vec())
        .send()
        .await?;
    assert_eq!(wrong_attempt.status(), 401);
    let first = client
        .put(query(0, start.lease_epoch.get()))
        .bearer_auth(&token)
        .body(data[..5].to_vec())
        .send()
        .await?;
    assert_eq!(first.status(), 200);
    let mismatch = client
        .put(query(2, start.lease_epoch.get()))
        .bearer_auth(&token)
        .body(data[2..].to_vec())
        .send()
        .await?;
    assert_eq!(mismatch.status(), 409);
    let body: serde_json::Value = mismatch.json().await?;
    assert_eq!(body["code"], "offset_mismatch");
    assert_eq!(body["status"]["received"], 5);
    let rest = client
        .put(query(5, start.lease_epoch.get()))
        .bearer_auth(&token)
        .body(data[5..].to_vec())
        .send()
        .await?;
    let done: serde_json::Value = rest.json().await?;
    assert_eq!(done["state"], "complete");
    let download = client
        .get(format!("{base}/{sha}"))
        .bearer_auth(&token)
        .header("Range", "bytes=6-8")
        .send()
        .await?;
    assert_eq!(download.status(), 206);
    assert_eq!(download.bytes().await?.as_ref(), &data[6..9]);

    // An artifact event for the verified blob is applied.
    node.send_raw_events(vec![(1, json!({
        "kind": "artifact", "job": start.job, "attempt": start.attempt, "leaseEpoch": start.lease_epoch,
        "artifactKind": "raw_output", "name": "protocol.ndjson", "sha256": sha, "size": data.len(), "mediaType": null
    }))]).await?;
    assert_eq!(hub.count("SELECT count(*) FROM artifacts")?, 1);

    // Wrong bytes for a digest are discarded.
    let other_sha = qarig_protocol::Sha256Digest::of(b"something else").to_hex();
    let bad = client
        .put(format!(
            "{base}/{other_sha}?job={}&attempt={}&leaseEpoch={}&offset=0&size=3",
            start.job.get(),
            start.attempt.get(),
            start.lease_epoch.get()
        ))
        .bearer_auth(&token)
        .body(b"abc".to_vec())
        .send()
        .await?;
    assert_eq!(bad.status(), 422);
    assert_eq!(
        bad.json::<serde_json::Value>().await?["code"],
        "digest_mismatch"
    );
    hub.shutdown().await
}

#[tokio::test]
async fn the_hub_decides_when_a_running_job_is_quiet() -> TestResult {
    let config = format!("{}\n[hub]\nquiet_after_s = 1\n", common::DEFAULT_CONFIG);
    let hub = TestHub::start_with(&config).await?;
    let mut node = hub.node("win-laptop", node_info(&[])).await?;
    let job = hub.api.dispatch_ok("tester", "x").await?;
    let start = start_job(&mut node).await?;
    node.events(vec![accepted(&start), started(&start)]).await?;
    let view = hub
        .api
        .job_until(job, |j| !j["quietSince"].is_null())
        .await?;
    assert_eq!(view["state"], "running");
    let board: serde_json::Value = hub.api.get("/api/v1/board").await?;
    assert_eq!(board["counts"]["quiet"], 1);
    // New output ends the quiet period.
    node.events(vec![KnownEvent::Step(StepEvent {
        job: start.job,
        lease_epoch: start.lease_epoch,
        step: Step {
            attempt: start.attempt,
            seq: 1,
            node_time: Timestamp::now(),
            source: None,
            parser_version: "test/1".into(),
            truncated: false,
            turn_id: None,
            parent_call_id: None,
            payload: StepPayload::Lifecycle {
                event: "turn_started".into(),
                text: None,
            },
        },
    })])
    .await?;
    let view = hub.api.job(job).await?;
    assert!(view["quietSince"].is_null());
    assert_eq!(view["untrusted"]["nowDoing"], "turn_started");
    // The next one counts from that output.
    let received = hub.count("SELECT received_at_ms FROM steps WHERE seq = 1")?;
    hub.api
        .job_until(job, |j| !j["quietSince"].is_null())
        .await?;
    let quiet = hub.count("SELECT quiet_since_ms FROM jobs")?;
    assert_eq!(quiet, received + 1000);
    hub.shutdown().await
}
