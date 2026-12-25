//! A hub restored from a backup runs no job again that may have run since (ADR 0025,
//! protocol §7.1): the database is really copied away, the hub goes on, and the copy is
//! put back.

mod common;

use std::time::Duration;

use common::{DEFAULT_CONFIG, FakeNode, NodeSpec, TestHub, TestResult, eventually, node_info};
use qarig_protocol::domain::Outcome;
use qarig_protocol::ids::{AttemptNo, JobId, LeaseEpoch, SessionId};
use qarig_protocol::node::{
    AttemptPhase, HubFrame, JobAccepted, JobFinished, JobRejected, JobStarted, KnownEvent,
    ProcessIdentity, RejectReason, RunningAttempt, StartJob, StopReason,
};
use serde_json::{Value, json};

/// How long a node is watched for a job it must not get.
const QUIET: Duration = Duration::from_millis(500);

/// How far `--after-restore` skips ahead with job ids and lease epochs (documented in
/// `docs/protocol.md` §7.1).
const SKIP: u64 = 100_000;

async fn connect(hub: &TestHub, spec: NodeSpec) -> TestResult<FakeNode> {
    FakeNode::connect(&hub.hub.node_url(), spec)
        .await?
        .map_err(|r| format!("rejected: {r:?}").into())
}

async fn start_job(node: &mut FakeNode) -> TestResult<StartJob> {
    match node.command().await? {
        HubFrame::StartJob(start) => Ok(start),
        other => Err(format!("expected start_job, got {other:?}").into()),
    }
}

/// What the node keeps of having received `start`: its highest job id and lease epoch.
fn remember(spec: &mut NodeSpec, start: &StartJob) {
    spec.highest_job_id = spec.highest_job_id.max(Some(start.job.get()));
    spec.highest_lease_epoch = spec.highest_lease_epoch.max(Some(start.lease_epoch.get()));
}

/// Sends `events`, waits for their acknowledgement, and notes it in the node's spec: a
/// node deletes what was acknowledged.
async fn acknowledged(node: &mut FakeNode, events: Vec<KnownEvent>) -> TestResult {
    let acked = node.events(events).await?;
    node.spec.highest_seq = Some(acked);
    node.spec.acked_seq = Some(acked);
    Ok(())
}

/// The node runs `start` to its end and the hub acknowledges it.
async fn run_to_end(node: &mut FakeNode, start: &StartJob) -> TestResult {
    remember(&mut node.spec, start);
    acknowledged(node, vec![accepted(start), started(start), finished(start)]).await
}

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
        session_id: Some(SessionId::new(format!(
            "thread-{}",
            start.lease_epoch.get()
        ))),
        process: ProcessIdentity {
            pid: 4242,
            start_time: 7,
        },
        runtime_version: None,
        working_directory: "/work/repo".into(),
        transcript_path: None,
        model: None,
        quota_start: None,
        commit: None,
    })
}

fn finished(start: &StartJob) -> KnownEvent {
    KnownEvent::JobFinished(JobFinished {
        job: start.job,
        attempt: start.attempt,
        lease_epoch: start.lease_epoch,
        outcome: Outcome::Completed,
        verdict: None,
        exit: None,
        stop_requested: false,
        duration_ms: Some(5),
        error: None,
        tree_gone: true,
        truncated: false,
        quota_end: None,
        checks: vec![],
    })
}

fn rejected(start: &StartJob) -> KnownEvent {
    KnownEvent::JobRejected(JobRejected {
        job: start.job,
        attempt: start.attempt,
        lease_epoch: start.lease_epoch,
        reason: RejectReason::PolicyDenied,
        detail: None,
        truncated: false,
    })
}

/// `node-b` preferred, so that a job goes there as soon as it may.
fn two_nodes(hub: &str) -> String {
    format!("{DEFAULT_CONFIG}\n[nodes.node-b]\npriority = 10\n[hub]\n{hub}\n")
}

async fn outcome(hub: &TestHub, job: u64) -> TestResult<Value> {
    Ok(hub.api.job_until(job, |j| j["state"] == "finished").await?["outcome"].clone())
}

async fn paused(hub: &TestHub) -> TestResult<Value> {
    let board: Value = hub.api.get("/api/v1/board").await?;
    Ok(board["hubPaused"]["nodes"].clone())
}

/// Every node known, then the hub is stopped with `job` queued and the backup taken.
async fn backup_with_a_queued_job(config: &str) -> TestResult<(TestHub, NodeSpec, NodeSpec, u64)> {
    let hub = TestHub::start_with(config).await?;
    let a = hub.node("node-a", node_info(&[])).await?;
    let b = hub.node("node-b", node_info(&[])).await?;
    let (a_spec, b_spec) = (a.spec.clone(), b.spec.clone());
    a.close().await?;
    b.close().await?;
    offline(&hub).await?;
    let job = hub.api.dispatch_ok("tester", "x").await?;
    let hub = hub.back_up(config).await?;
    Ok((hub, a_spec, b_spec, job))
}

async fn offline(hub: &TestHub) -> TestResult {
    eventually(|| async {
        let nodes: Vec<Value> = hub.api.get("/api/v1/nodes").await?;
        Ok(nodes.iter().all(|n| n["online"] == false).then_some(()))
    })
    .await
}

/// The job was queued in the backup, ran to its end after it, and its node has forgotten
/// it, as nodes do once everything is acknowledged. The restored hub finds out from the
/// node's `authenticate` and does not run the job again.
#[tokio::test]
async fn a_job_that_finished_after_the_backup_is_not_run_again() -> TestResult {
    let config = two_nodes("");
    let (hub, a_spec, b_spec, job) = backup_with_a_queued_job(&config).await?;
    let mut a = connect(&hub, a_spec).await?;
    let start = start_job(&mut a).await?;
    run_to_end(&mut a, &start).await?;
    assert_eq!(outcome(&hub, job).await?, "completed");
    let a_spec = a.spec.clone();

    let hub = hub.restore(&config, false).await?;
    assert_eq!(hub.api.job(job).await?["state"], "queued");
    let mut a = connect(&hub, a_spec).await?;
    // node-a is reconciled at once; the hub waits for node-b too, which may have run jobs
    // as well.
    a.no_command(QUIET).await?;
    assert_eq!(paused(&hub).await?, json!(["node-b"]));
    assert_eq!(hub.api.job(job).await?["state"], "queued");
    let mut b = connect(&hub, b_spec).await?;
    assert_eq!(outcome(&hub, job).await?, "lost");
    let view = hub.api.job(job).await?;
    let error = view["untrusted"]["error"].as_str().unwrap_or_default();
    assert!(error.contains("restored from a backup"), "{view}");
    assert!(paused(&hub).await?.is_null());
    a.no_command(QUIET).await?;
    b.no_command(QUIET).await?;
    hub.shutdown().await
}

/// With `--after-restore` it does not matter which node connects first: without it, a node
/// that shows no loss would get the job before the one that ran it is back.
#[tokio::test]
async fn after_restore_waits_before_any_node_shows_the_loss() -> TestResult {
    let config = two_nodes("");
    let (hub, a_spec, b_spec, job) = backup_with_a_queued_job(&config).await?;
    let mut a = connect(&hub, a_spec).await?;
    let start = start_job(&mut a).await?;
    run_to_end(&mut a, &start).await?;
    let a_spec = a.spec.clone();

    let hub = hub.restore(&config, true).await?;
    assert_eq!(paused(&hub).await?, json!(["node-a", "node-b"]));
    let mut b = connect(&hub, b_spec).await?;
    b.no_command(QUIET).await?;
    let _a = connect(&hub, a_spec).await?;
    assert_eq!(outcome(&hub, job).await?, "lost");
    b.no_command(QUIET).await?;
    hub.shutdown().await
}

/// In the backup the job is assigned to node-a, which rejected it afterwards; node-b then
/// ran it. Neither says anything about it now, and `start_job` must not be sent again.
#[tokio::test]
async fn a_job_assigned_in_the_backup_is_not_sent_again() -> TestResult {
    for after_restore in [false, true] {
        let config = two_nodes("");
        let hub = TestHub::start_with(&config).await?;
        let b = hub.node("node-b", node_info(&[])).await?;
        let b_spec = b.spec.clone();
        b.close().await?;
        offline(&hub).await?;
        let mut a = hub.node("node-a", node_info(&[])).await?;
        let job = hub.api.dispatch_ok("tester", "x").await?;
        let first = start_job(&mut a).await?;
        remember(&mut a.spec, &first);
        let hub = hub.back_up(&config).await?;
        let mut a = connect(&hub, a.spec.clone()).await?;
        let again = start_job(&mut a).await?;
        assert_eq!(again.lease_epoch, first.lease_epoch, "a normal reconnect");
        acknowledged(&mut a, vec![rejected(&first)]).await?;
        let mut b = connect(&hub, b_spec).await?;
        let second = start_job(&mut b).await?;
        assert_eq!(second.job.get(), job);
        run_to_end(&mut b, &second).await?;
        assert_eq!(outcome(&hub, job).await?, "completed");
        let (a_spec, b_spec) = (a.spec.clone(), b.spec.clone());

        let hub = hub.restore(&config, after_restore).await?;
        assert_eq!(hub.api.job(job).await?["state"], "assigned");
        let mut a = connect(&hub, a_spec).await?;
        a.no_command(QUIET).await?;
        assert_eq!(outcome(&hub, job).await?, "lost", "{after_restore}");
        let mut b = connect(&hub, b_spec).await?;
        b.no_command(QUIET).await?;
        a.no_command(QUIET).await?;
        hub.shutdown().await?;
    }
    Ok(())
}

/// The hub gives a job id out again that was in use after the backup; the node still runs
/// the old job with that number. The old attempt is not taken for the new job, which runs.
#[tokio::test]
async fn an_attempt_is_not_taken_for_a_new_job_with_the_same_id() -> TestResult {
    let config = DEFAULT_CONFIG;
    let hub = TestHub::start_with(config).await?;
    let node = hub.node("node-a", node_info(&[])).await?;
    let spec = node.spec.clone();
    node.close().await?;
    let hub = hub.back_up(config).await?;
    let mut node = connect(&hub, spec).await?;
    let old = hub.api.dispatch_ok("tester", "old").await?;
    let start = start_job(&mut node).await?;
    remember(&mut node.spec, &start);
    acknowledged(&mut node, vec![accepted(&start), started(&start)]).await?;
    let mut spec = node.spec.clone();
    spec.running = vec![RunningAttempt {
        job: start.job,
        attempt: start.attempt,
        lease_epoch: start.lease_epoch,
        job_key: start.job_key,
        phase: AttemptPhase::Running,
        process: None,
        session_id: None,
        stop_requested: false,
    }];

    let hub = hub.restore(config, false).await?;
    // Before any node shows the loss, so it gets the old number.
    let new = hub.api.dispatch_ok("tester", "new").await?;
    assert_eq!(new, old);
    let mut node = connect(&hub, spec).await?;
    match node.command().await? {
        HubFrame::StopJob(stop) => {
            assert_eq!(stop.reason, StopReason::LeaseRevoked);
            assert_eq!(stop.lease_epoch, start.lease_epoch);
        }
        other => return Err(format!("expected stop_job, got {other:?}").into()),
    }
    let fresh = start_job(&mut node).await?;
    assert_eq!((fresh.job, fresh.prompt.as_str()), (JobId::new(new), "new"));
    assert!(fresh.lease_epoch > start.lease_epoch);
    hub.shutdown().await
}

/// What `start` looks like to a node that still runs it.
fn still_runs(start: &StartJob) -> RunningAttempt {
    RunningAttempt {
        job: start.job,
        attempt: start.attempt,
        lease_epoch: start.lease_epoch,
        job_key: start.job_key,
        phase: AttemptPhase::Running,
        process: None,
        session_id: None,
        stop_requested: false,
    }
}

/// The next `stop_job` must revoke `start`.
async fn revoked(node: &mut FakeNode, start: &StartJob) -> TestResult {
    match node.command().await? {
        HubFrame::StopJob(stop) => {
            assert_eq!(stop.reason, StopReason::LeaseRevoked);
            assert_eq!(stop.lease_epoch, start.lease_epoch);
            Ok(())
        }
        other => Err(format!("expected stop_job, got {other:?}").into()),
    }
}

/// The new job with an old number was dispatched before the hub's latest start, so its
/// number says nothing: the key tells it from the old job, whose attempt is still running.
#[tokio::test]
async fn an_old_attempt_is_not_taken_for_a_new_job_after_another_restart() -> TestResult {
    let config = DEFAULT_CONFIG;
    let hub = TestHub::start_with(config).await?;
    let node = hub.node("node-b", node_info(&[])).await?;
    let spec = node.spec.clone();
    node.close().await?;
    let hub = hub.back_up(config).await?;
    let mut node = connect(&hub, spec).await?;
    let old = hub.api.dispatch_ok("tester", "old").await?;
    let start = start_job(&mut node).await?;
    remember(&mut node.spec, &start);
    acknowledged(&mut node, vec![accepted(&start), started(&start)]).await?;
    let mut spec = node.spec.clone();
    spec.running = vec![still_runs(&start)];

    let hub = hub.restore(config, false).await?;
    let new = hub.api.dispatch_ok("tester", "new").await?;
    assert_eq!(new, old);
    let hub = hub.restart(config).await?;
    let mut node = connect(&hub, spec).await?;
    revoked(&mut node, &start).await?;
    // The old agent's end does not end the new job either.
    node.events(vec![finished(&start)]).await?;
    let view = hub.api.job_until(new, |j| j["state"] == "finished").await?;
    assert_eq!(view["outcome"], "lost", "{view}");
    assert_eq!(view["attempts"], 0, "{view}");
    assert!(view["nodeOutcome"].is_null(), "{view}");
    hub.shutdown().await
}

/// The same backup restored twice skips to the same numbers twice. The node was away for the
/// second time, so that the hub gave it up and counted the new job as an older one at its
/// next start.
#[tokio::test]
async fn the_same_backup_restored_twice_does_not_mix_up_jobs() -> TestResult {
    let config = format!("{DEFAULT_CONFIG}\n[hub]\nlost_after_s = 1\n");
    let hub = TestHub::start_with(&config).await?;
    let node = hub.node("node-b", node_info(&[])).await?;
    let spec = node.spec.clone();
    node.close().await?;
    let hub = hub.back_up(&config).await?;
    let hub = hub.restore(&config, true).await?;
    let mut node = connect(&hub, spec).await?;
    let first = hub.api.dispatch_ok("tester", "first").await?;
    let start = start_job(&mut node).await?;
    remember(&mut node.spec, &start);
    acknowledged(&mut node, vec![accepted(&start), started(&start)]).await?;
    let mut spec = node.spec.clone();
    spec.running = vec![still_runs(&start)];

    let hub = hub.restore(&config, true).await?;
    eventually(|| async { Ok(paused(&hub).await?.is_null().then_some(())) }).await?;
    let second = hub.api.dispatch_ok("tester", "second").await?;
    assert_eq!(second, first);
    let hub = hub.restart(&config).await?;
    let mut node = connect(&hub, spec).await?;
    revoked(&mut node, &start).await?;
    node.events(vec![finished(&start)]).await?;
    let view = hub
        .api
        .job_until(second, |j| j["state"] == "finished")
        .await?;
    // Uncertain by its number, so not run; but not the old job's result.
    assert_eq!(view["outcome"], "lost", "{view}");
    assert_eq!(view["attempts"], 0, "{view}");
    // The next one has a number and an epoch of its own.
    let third = hub.api.dispatch_ok("tester", "third").await?;
    assert!(third > second);
    let fresh = start_job(&mut node).await?;
    assert_eq!(fresh.job.get(), third);
    assert!(fresh.lease_epoch > start.lease_epoch);
    assert!(fresh.job_key.is_some() && fresh.job_key != start.job_key);
    hub.shutdown().await
}

/// A node claims that the hub lost state. Whatever it ran it could run, so only the queued
/// jobs it could run end; the others wait on and run.
#[tokio::test]
async fn a_sign_of_loss_ends_only_jobs_that_node_could_have_run() -> TestResult {
    let config = DEFAULT_CONFIG;
    let hub = TestHub::start_with(config).await?;
    let a = hub.node("node-a", node_info(&[])).await?;
    let mut a_spec = a.spec.clone();
    a.close().await?;
    let b = hub.node("node-b", node_info(&["phone"])).await?;
    let b_spec = b.spec.clone();
    b.close().await?;
    offline(&hub).await?;
    let plain = hub.api.dispatch_ok("tester", "plain").await?;
    let phone = hub.api.dispatch_ok("phone-tester", "phone").await?;
    let named = hub
        .api
        .dispatch("tester", "named", json!({ "node": "node-b" }))
        .await?
        .1["job"]
        .as_u64()
        .ok_or("no job")?;
    let hub = hub.restart(config).await?;
    a_spec.highest_lease_epoch = Some(1_000);
    let _a = connect(&hub, a_spec).await?;
    let mut b = connect(&hub, b_spec).await?;
    assert_eq!(outcome(&hub, plain).await?, "lost");
    let start = start_job(&mut b).await?;
    assert_eq!(start.job.get(), phone);
    run_to_end(&mut b, &start).await?;
    let next = loop {
        if let HubFrame::StartJob(next) = b.command().await? {
            break next;
        }
    };
    assert_eq!(next.job.get(), named);
    hub.shutdown().await
}

/// Another node's claim does not end an attempt whose `start_job` was lost with the
/// connection of a node that itself shows no loss: had it answered since the backup, the
/// hub would miss that answer.
#[tokio::test]
async fn a_sign_of_loss_keeps_another_nodes_assigned_attempt() -> TestResult {
    let config = two_nodes("");
    let hub = TestHub::start_with(&config).await?;
    let a = hub.node("node-a", node_info(&[])).await?;
    let mut a_spec = a.spec.clone();
    a.close().await?;
    let mut b = hub.node("node-b", node_info(&[])).await?;
    let job = hub.api.dispatch_ok("tester", "x").await?;
    let first = start_job(&mut b).await?;
    remember(&mut b.spec, &first);
    let hub = hub.restart(&config).await?;
    a_spec.highest_lease_epoch = Some(1_000);
    let _a = connect(&hub, a_spec).await?;
    let mut b = connect(&hub, b.spec.clone()).await?;
    let again = start_job(&mut b).await?;
    assert_eq!(
        (again.job.get(), again.lease_epoch),
        (job, first.lease_epoch)
    );
    hub.shutdown().await
}

/// A node that is given up may have run the jobs it could run, one that never reported what
/// it offers any job.
#[tokio::test]
async fn a_node_given_up_during_the_wait_may_have_run_its_jobs() -> TestResult {
    let config = two_nodes("lost_after_s = 2");
    let hub = TestHub::start_with(&config).await?;
    let a = hub.node("node-a", node_info(&[])).await?;
    let mut a_spec = a.spec.clone();
    a.close().await?;
    let b = hub.node("node-b", node_info(&["phone"])).await?;
    b.close().await?;
    offline(&hub).await?;
    let phone = hub.api.dispatch_ok("phone-tester", "phone").await?;
    let hub = hub.restart(&config).await?;
    a_spec.highest_lease_epoch = Some(1_000);
    let _a = connect(&hub, a_spec).await?;
    assert_eq!(outcome(&hub, phone).await?, "lost");
    hub.shutdown().await
}

/// An attempt that still runs is taken over, as before: its job is from before the
/// restore.
#[tokio::test]
async fn a_running_attempt_from_before_the_restore_is_adopted() -> TestResult {
    let config = two_nodes("");
    let (hub, a_spec, b_spec, job) = backup_with_a_queued_job(&config).await?;
    let mut a = connect(&hub, a_spec).await?;
    let start = start_job(&mut a).await?;
    remember(&mut a.spec, &start);
    acknowledged(&mut a, vec![accepted(&start), started(&start)]).await?;
    let mut a_spec = a.spec.clone();
    a_spec.running = vec![RunningAttempt {
        job: start.job,
        attempt: start.attempt,
        lease_epoch: start.lease_epoch,
        job_key: start.job_key,
        phase: AttemptPhase::Running,
        process: None,
        session_id: None,
        stop_requested: false,
    }];
    let hub = hub.restore(&config, true).await?;
    let _b = connect(&hub, b_spec).await?;
    let mut a = connect(&hub, a_spec).await?;
    a.no_command(QUIET).await?;
    let view = hub.api.job(job).await?;
    assert_eq!(view["state"], "running", "{view}");
    assert!(paused(&hub).await?.is_null());
    acknowledged(&mut a, vec![finished(&start)]).await?;
    assert_eq!(outcome(&hub, job).await?, "completed");
    hub.shutdown().await
}

/// The end of the wait and the end of the queued jobs are one step: when the hub dies in
/// between (here the database refuses to end a job), it still waits after a restart, and
/// the job is not run.
#[tokio::test]
async fn a_crash_before_the_queued_jobs_ended_does_not_run_them() -> TestResult {
    let config = DEFAULT_CONFIG;
    let hub = TestHub::start_with(config).await?;
    let node = hub.node("node-a", node_info(&[])).await?;
    let spec = node.spec.clone();
    node.close().await?;
    offline(&hub).await?;
    let job = hub.api.dispatch_ok("tester", "x").await?;
    let hub = hub.back_up(config).await?;
    let mut node = connect(&hub, spec).await?;
    let start = start_job(&mut node).await?;
    run_to_end(&mut node, &start).await?;
    let spec = node.spec.clone();

    let hub = hub.restore(config, false).await?;
    hub.write_db(
        "CREATE TRIGGER no_end BEFORE UPDATE OF state ON jobs WHEN NEW.state = 'finished'
         BEGIN SELECT RAISE(ABORT, 'disk full'); END",
    )?;
    let mut node = connect(&hub, spec.clone()).await?;
    node.no_command(QUIET).await?;
    assert_eq!(paused(&hub).await?, json!(["node-a"]));
    let TestHub {
        hub: handle, dir, ..
    } = hub;
    handle.crash();
    drop(node);
    let hub = TestHub::start_in(dir, config).await?;
    assert_eq!(paused(&hub).await?, json!(["node-a"]));
    hub.write_db("DROP TRIGGER no_end")?;
    let mut node = connect(&hub, spec).await?;
    assert_eq!(outcome(&hub, job).await?, "lost");
    node.no_command(QUIET).await?;
    hub.shutdown().await
}

/// Jobs dispatched after the restore wait for the reconciliation and then run, under
/// numbers no job from before can have; a job a node rejects then is offered again.
#[tokio::test]
async fn jobs_dispatched_after_the_restore_run() -> TestResult {
    let config = two_nodes("");
    let (hub, a_spec, b_spec, old) = backup_with_a_queued_job(&config).await?;
    let hub = hub.restore(&config, true).await?;
    let new = hub.api.dispatch_ok("tester", "new").await?;
    assert_eq!(new, old + SKIP + 1);
    let mut b = connect(&hub, b_spec).await?;
    b.no_command(QUIET).await?;
    assert_eq!(hub.api.job(new).await?["state"], "queued");
    let mut a = connect(&hub, a_spec).await?;
    let start = start_job(&mut b).await?;
    assert_eq!(start.job.get(), new);
    assert!(start.lease_epoch > LeaseEpoch::new(SKIP));
    assert_eq!(start.attempt, AttemptNo::FIRST);
    b.events(vec![rejected(&start)]).await?;
    let start = start_job(&mut a).await?;
    assert_eq!(start.job.get(), new);
    run_to_end(&mut a, &start).await?;
    assert_eq!(outcome(&hub, new).await?, "completed");
    assert_eq!(outcome(&hub, old).await?, "lost");
    hub.shutdown().await
}

/// A restart during the wait does not count the jobs dispatched since the restore as older
/// ones when a node shows the loss afterwards.
#[tokio::test]
async fn a_restart_during_the_wait_keeps_new_jobs() -> TestResult {
    let config = two_nodes("");
    let (hub, a_spec, b_spec, old) = backup_with_a_queued_job(&config).await?;
    let mut a = connect(&hub, a_spec).await?;
    let start = start_job(&mut a).await?;
    run_to_end(&mut a, &start).await?;
    let a_spec = a.spec.clone();
    let hub = hub.restore(&config, true).await?;
    let new = hub.api.dispatch_ok("tester", "new").await?;
    let hub = hub.restart(&config).await?;
    assert_eq!(paused(&hub).await?, json!(["node-a", "node-b"]));
    // Its acknowledged events are more than the restored hub received.
    let a = connect(&hub, a_spec).await?;
    assert!(!a.welcome.accepts_new_work);
    let mut b = connect(&hub, b_spec).await?;
    assert_eq!(start_job(&mut b).await?.job.get(), new);
    assert_eq!(outcome(&hub, old).await?, "lost");
    hub.shutdown().await
}

/// A node that never comes back is waited for until `lost_after_s`, no longer.
#[tokio::test]
async fn a_node_offline_beyond_lost_after_s_is_not_waited_for() -> TestResult {
    let config = two_nodes("lost_after_s = 2");
    let (hub, _, b_spec, old) = backup_with_a_queued_job(&config).await?;
    let hub = hub.restore(&config, true).await?;
    let new = hub.api.dispatch_ok("tester", "new").await?;
    let mut b = connect(&hub, b_spec).await?;
    assert_eq!(paused(&hub).await?, json!(["node-a"]));
    let start = start_job(&mut b).await?;
    assert_eq!(start.job.get(), new);
    assert_eq!(outcome(&hub, old).await?, "lost");
    b.no_command(QUIET).await?;
    hub.shutdown().await
}

/// Without a sign of lost state nothing changes: a restart keeps queued and assigned jobs.
#[tokio::test]
async fn an_ordinary_restart_keeps_jobs() -> TestResult {
    let config = DEFAULT_CONFIG;
    let hub = TestHub::start_with(config).await?;
    let mut node = hub.node("node-a", node_info(&[])).await?;
    let first = hub.api.dispatch_ok("tester", "first").await?;
    let second = hub.api.dispatch_ok("tester", "second").await?;
    let start = start_job(&mut node).await?;
    assert_eq!(start.job.get(), first);
    let hub = hub.restart(config).await?;
    let mut node = connect(&hub, node.spec.clone()).await?;
    let again = start_job(&mut node).await?;
    assert_eq!(again.lease_epoch, start.lease_epoch);
    run_to_end(&mut node, &again).await?;
    // Skips the `collect` of the first job.
    let next = loop {
        if let HubFrame::StartJob(next) = node.command().await? {
            break next;
        }
    };
    assert_eq!(next.job.get(), second);
    hub.shutdown().await
}
