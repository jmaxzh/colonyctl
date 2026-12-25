//! Managing nodes and choosing among them (ADR 0025): the node a dispatch names, draining,
//! forgetting and registering nodes, and quotas.

mod common;

use std::time::Duration;

use colonyctl_protocol::Timestamp;
use colonyctl_protocol::domain::RuntimeId;
use colonyctl_protocol::node::auth::NodeToken;
use colonyctl_protocol::node::{
    AttemptPhase, HubFrame, JobAccepted, JobRejected, KnownEvent, RateLimitEvent, RejectCode,
    RejectReason, RunningAttempt, StartJob,
};
use colonyctl_protocol::usage::{CreditsSnapshot, RateLimitSnapshot};
use common::{DEFAULT_CONFIG, FakeNode, NodeSpec, TestHub, TestResult, node_info};
use serde_json::{Value, json};

const QUIET: Duration = Duration::from_millis(400);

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

/// Dispatches for `node` and returns the job's id.
async fn dispatch_to(hub: &TestHub, node: &str) -> TestResult<u64> {
    let (status, body) = hub
        .api
        .dispatch("tester", "x", json!({ "node": node }))
        .await?;
    if status != 201 {
        return Err(format!("dispatch: {status} {body}").into());
    }
    body["job"].as_u64().ok_or_else(|| "no job id".into())
}

async fn act(hub: &TestHub, node: &str, action: &str) -> TestResult<(u16, Value)> {
    hub.api
        .post(&format!("/api/v1/nodes/{node}/{action}"), &json!({}))
        .await
}

async fn node_view(hub: &TestHub, name: &str) -> TestResult<Value> {
    let nodes: Vec<Value> = hub.api.get("/api/v1/nodes").await?;
    Ok(nodes
        .into_iter()
        .find(|n| n["name"] == name)
        .unwrap_or(Value::Null))
}

async fn waits_for(hub: &TestHub, job: u64, reason: &str) -> TestResult<Value> {
    let view = hub
        .api
        .job_until(job, |j| j["waitingFor"]["reason"] == reason)
        .await?;
    Ok(view["waitingFor"].clone())
}

/// The named node gets the job though another is preferred, and while it is offline the job
/// waits for it.
#[tokio::test]
async fn a_job_runs_on_the_node_its_dispatch_names() -> TestResult {
    let config = format!("{DEFAULT_CONFIG}\n[nodes.node-a]\npriority = 10\n");
    let hub = TestHub::start_with(&config).await?;
    let mut a = hub.node("node-a", node_info(&[])).await?;
    let mut b = hub.node("node-b", node_info(&[])).await?;
    let job = dispatch_to(&hub, "node-b").await?;
    assert_eq!(start_job(&mut b).await?.job.get(), job);
    assert_eq!(hub.api.job(job).await?["targetNode"], "node-b");
    let second = dispatch_to(&hub, "node-b").await?;
    let waiting = waits_for(&hub, second, "capacity").await?;
    assert_eq!(waiting["node"], "node-b");
    b.close().await?;
    let waiting = waits_for(&hub, second, "node_offline").await?;
    assert_eq!(waiting["node"], "node-b");
    a.heartbeat(vec![]).await?;
    a.no_command(QUIET).await?;
    // A registered node that never connected is waited for as well.
    hub.provision("node-c").await?;
    let third = dispatch_to(&hub, "node-c").await?;
    let waiting = waits_for(&hub, third, "node_offline").await?;
    assert_eq!(waiting["node"], "node-c");
    a.no_command(QUIET).await?;
    hub.shutdown().await
}

#[tokio::test]
async fn an_unknown_or_forgotten_node_fails_at_dispatch() -> TestResult {
    let hub = TestHub::start().await?;
    let _a = hub.node("node-a", node_info(&[])).await?;
    hub.provision("node-b").await?;
    assert_eq!(act(&hub, "node-b", "forget").await?.0, 200);
    for name in ["node-x", "node-b"] {
        let (status, body) = hub
            .api
            .dispatch("tester", "x", json!({ "node": name }))
            .await?;
        assert_eq!(status, 422, "{body}");
        assert_eq!(body["code"], "unsatisfiable_requirements");
        assert_eq!(
            body["missing"],
            json!([{"requirement": "node", "value": name, "nodesWithIt": []}])
        );
    }
    // Known, but it cannot run the job.
    let (status, body) = hub
        .api
        .dispatch("phone-tester", "x", json!({ "node": "node-a" }))
        .await?;
    assert_eq!(status, 422, "{body}");
    assert_eq!(body["missing"][0]["requirement"], "resource");
    assert_eq!(hub.count("SELECT count(*) FROM jobs")?, 0);
    hub.shutdown().await
}

/// A node that shows lost state does not take over a queued job that named another node,
/// neither while it is connected nor when it is gone.
#[tokio::test]
async fn an_attempt_on_another_node_than_the_named_one_is_not_adopted() -> TestResult {
    for gone in [false, true] {
        let config = format!("{DEFAULT_CONFIG}\n[hub]\nlost_after_s = 2\n");
        let hub = TestHub::start_with(&config).await?;
        let a = hub.node("node-a", node_info(&[])).await?;
        let mut spec = a.spec.clone();
        a.close().await?;
        hub.provision("node-b").await?;
        let job = dispatch_to(&hub, "node-b").await?;
        let hub = hub.restart(&config).await?;
        spec.highest_lease_epoch = Some(100);
        // With a backlog the hub cannot reconcile yet.
        spec.highest_seq = gone.then_some(3);
        spec.running = vec![RunningAttempt {
            job: colonyctl_protocol::ids::JobId::new(job),
            attempt: colonyctl_protocol::ids::AttemptNo::FIRST,
            lease_epoch: colonyctl_protocol::ids::LeaseEpoch::new(50),
            job_key: None,
            phase: AttemptPhase::Running,
            process: None,
            session_id: None,
            stop_requested: false,
        }];
        let mut a = connect(&hub, spec).await?;
        if gone {
            a.close().await?;
        } else {
            match a.command().await? {
                HubFrame::StopJob(stop) => assert_eq!(stop.job.get(), job),
                other => return Err(format!("expected stop_job, got {other:?}").into()),
            }
        }
        let view = hub.api.job_until(job, |j| j["state"] == "finished").await?;
        assert_eq!(view["outcome"], "lost");
        assert_eq!(view["attempts"], 0, "{view}");
        hub.shutdown().await?;
    }
    Ok(())
}

/// A draining node finishes what it runs and gets nothing new, also after a restart of the
/// hub, until it is resumed.
#[tokio::test]
async fn a_draining_node_gets_no_new_jobs() -> TestResult {
    let hub = TestHub::start().await?;
    let mut info = node_info(&[]);
    info.max_parallel = 2;
    let mut node = hub.node("node-a", info).await?;
    let running = hub.api.dispatch_ok("tester", "running").await?;
    let first = start_job(&mut node).await?;

    let (status, body) = act(&hub, "node-a", "drain").await?;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["changed"], true);
    assert_eq!(body["node"]["draining"], true);
    assert_eq!(body["node"]["acceptsNewWork"], false);
    assert_eq!(body["node"]["running"], 1, "assigned counts");
    assert_eq!(act(&hub, "node-a", "drain").await?.1["changed"], false);
    let queued = hub.api.dispatch_ok("tester", "queued").await?;
    let waiting = waits_for(&hub, queued, "draining").await?;
    assert_eq!(waiting["node"], "node-a");
    node.no_command(QUIET).await?;
    assert_eq!(hub.api.job(running).await?["state"], "assigned");

    let hub = hub.restart(DEFAULT_CONFIG).await?;
    let mut node = connect(&hub, node.spec.clone()).await?;
    // The running attempt goes on: its `start_job` is sent again on the new connection.
    assert_eq!(start_job(&mut node).await?.lease_epoch, first.lease_epoch);
    node.heartbeat(vec![]).await?;
    node.no_command(QUIET).await?;
    assert_eq!(node_view(&hub, "node-a").await?["draining"], true);

    let (_, body) = act(&hub, "node-a", "resume").await?;
    assert_eq!(
        (&body["changed"], &body["node"]["draining"]),
        (&json!(true), &json!(false))
    );
    assert_eq!(start_job(&mut node).await?.job.get(), queued);
    assert_eq!(act(&hub, "node-x", "drain").await?.0, 404);
    hub.shutdown().await
}

/// Forgetting a node ends its connection and token, its attempts, and the queued jobs only
/// it could run; the others go on. Its history stays.
#[tokio::test]
async fn forgetting_a_node() -> TestResult {
    let hub = TestHub::start().await?;
    let mut a = hub.node("node-a", node_info(&["phone"])).await?;
    let spec = a.spec.clone();
    let running = hub.api.dispatch_ok("tester", "running").await?;
    let start = start_job(&mut a).await?;
    a.events(vec![KnownEvent::JobAccepted(JobAccepted {
        job: start.job,
        attempt: start.attempt,
        lease_epoch: start.lease_epoch,
    })])
    .await?;
    let named = dispatch_to(&hub, "node-a").await?;
    let phone = hub.api.dispatch_ok("phone-tester", "x").await?;
    let any = hub.api.dispatch_ok("tester", "any").await?;
    let mut b = hub.node("node-b", node_info(&[])).await?;
    assert_eq!(start_job(&mut b).await?.job.get(), any);
    let later = hub.api.dispatch_ok("tester", "later").await?;

    let (status, body) = act(&hub, "node-a", "forget").await?;
    assert_eq!(
        (status, &body),
        (200, &json!({"node": "node-a", "changed": true}))
    );
    loop {
        match a.frame().await? {
            Some(HubFrame::Rejected(r)) => {
                assert_eq!((r.code, r.retry_after_s), (RejectCode::AuthFailed, None));
                break;
            }
            Some(_) => {}
            None => return Err("closed without a reason".into()),
        }
    }
    let Err(refused) = FakeNode::connect(&hub.hub.node_url(), spec).await? else {
        return Err("a forgotten node connected".into());
    };
    assert_eq!(refused.code, RejectCode::AuthFailed);
    let keys = std::fs::read_to_string(hub.data_dir().join("secrets").join("node-keys"))?;
    assert_eq!(keys.lines().count(), 1, "node-b's key only");

    let view = hub.api.job(running).await?;
    assert_eq!(view["outcome"], "lost", "{view}");
    let error = view["untrusted"]["error"].as_str().unwrap_or_default();
    assert!(error.contains("`node-a` was forgotten"), "{view}");
    for (job, says) in [
        (named, "`node-a`, which was forgotten"),
        (phone, "no node can run"),
    ] {
        let view = hub.api.job(job).await?;
        assert_eq!(view["outcome"], "infra_error", "{view}");
        let error = view["untrusted"]["error"].as_str().unwrap_or_default();
        assert!(error.contains(says), "{error}");
    }
    assert_eq!(hub.api.job(later).await?["state"], "queued");
    assert!(node_view(&hub, "node-a").await?.is_null());
    assert_eq!(
        hub.count("SELECT count(*) FROM attempts WHERE node = 'node-a'")?,
        1
    );
    let (_, body) = act(&hub, "node-a", "forget").await?;
    assert_eq!(body["changed"], false);
    assert_eq!(act(&hub, "node-a", "drain").await?.0, 404);
    assert_eq!(act(&hub, "node-x", "forget").await?.0, 404);
    hub.provision("local").await?;
    assert_eq!(act(&hub, "local", "forget").await?.0, 400);
    hub.shutdown().await
}

/// A job that named the forgotten node ends even when the node could not run it any more
/// (here it lost its phone): it would wait for good.
#[tokio::test]
async fn forgetting_a_node_ends_a_job_it_could_no_longer_run() -> TestResult {
    let hub = TestHub::start().await?;
    let a = hub.node("node-a", node_info(&["phone"])).await?;
    let mut spec = a.spec.clone();
    a.close().await?;
    let (status, body) = hub
        .api
        .dispatch("phone-tester", "x", json!({ "node": "node-a" }))
        .await?;
    assert_eq!(status, 201, "{body}");
    let job = body["job"].as_u64().ok_or("no job")?;
    spec.info = node_info(&[]);
    let _a = connect(&hub, spec).await?;
    act(&hub, "node-a", "forget").await?;
    let view = hub.api.job_until(job, |j| j["state"] == "finished").await?;
    assert_eq!(view["outcome"], "infra_error", "{view}");
    hub.shutdown().await
}

/// A job a node rejected with `stale_epoch` waits for that node; not once it is forgotten,
/// nor for a new machine registered under its name.
#[tokio::test]
async fn a_forgotten_nodes_stale_epoch_rejection_does_not_block_the_job() -> TestResult {
    for added_again in [false, true] {
        let config = format!("{DEFAULT_CONFIG}\n[nodes.node-a]\npriority = 10\n");
        let hub = TestHub::start_with(&config).await?;
        let mut a = hub.node("node-a", node_info(&[])).await?;
        let mut b = hub.node("node-b", node_info(&[])).await?;
        let job = hub.api.dispatch_ok("tester", "x").await?;
        let start = start_job(&mut a).await?;
        a.events(vec![KnownEvent::JobRejected(JobRejected {
            job: start.job,
            attempt: start.attempt,
            lease_epoch: start.lease_epoch,
            reason: RejectReason::StaleEpoch,
            detail: None,
            truncated: false,
        })])
        .await?;
        waits_for(&hub, job, "rejected").await?;
        b.no_command(QUIET).await?;
        act(&hub, "node-a", "forget").await?;
        if added_again {
            let (status, _) = hub
                .api
                .post("/api/v1/nodes", &json!({ "name": "node-a" }))
                .await?;
            assert_eq!(status, 201);
        }
        assert_eq!(start_job(&mut b).await?.job.get(), job);
        hub.shutdown().await?;
    }
    Ok(())
}

/// A node directory registered under another name, or with another hub, knows epochs this
/// hub did not give it. The hub gives out only higher ones and does not take them for a sign
/// that it lost state.
#[tokio::test]
async fn epochs_of_another_registration_are_no_sign_of_loss() -> TestResult {
    let hub = TestHub::start().await?;
    let token = hub.provision("desk").await?;
    let mut spec = NodeSpec::new(token, node_info(&[]));
    spec.foreign_lease_epoch = Some(500);
    let mut node = connect(&hub, spec).await?;
    assert!(node.welcome.accepts_new_work, "{:?}", node.welcome);
    let board: Value = hub.api.get("/api/v1/board").await?;
    assert!(board["hubPaused"].is_null());
    let job = hub.api.dispatch_ok("tester", "x").await?;
    assert_eq!(job, 1);
    assert_eq!(start_job(&mut node).await?.lease_epoch.get(), 501);
    assert_eq!(
        hub.count("SELECT count(*) FROM hub_meta WHERE key = 'restore_cutoff_job'")?,
        0
    );
    hub.shutdown().await
}

/// Names in use are refused; a forgotten one starts afresh, and its old token stays dead.
#[tokio::test]
async fn registering_nodes() -> TestResult {
    let hub = TestHub::start().await?;
    let add = async |name: &str| {
        hub.api
            .post("/api/v1/nodes", &json!({ "name": name }))
            .await
    };
    let (status, body) = add("node-a").await?;
    assert_eq!(status, 201, "{body}");
    let token: NodeToken = body["token"].as_str().unwrap_or_default().parse()?;
    for name in ["node-a", "local"] {
        let (status, body) = add(name).await?;
        assert_eq!((status, &body["code"]), (409, &json!("conflict")), "{name}");
    }
    let (status, body) = add("no spaces").await?;
    assert_eq!((status, &body["field"]), (400, &json!("name")), "{body}");

    let mut info = node_info(&["phone"]);
    info.max_parallel = 2;
    let old = NodeSpec::new(token, info);
    connect(&hub, old.clone()).await?.close().await?;
    act(&hub, "node-a", "drain").await?;
    act(&hub, "node-a", "forget").await?;
    let (status, body) = add("node-a").await?;
    assert_eq!(status, 201, "{body}");
    let token: NodeToken = body["token"].as_str().unwrap_or_default().parse()?;
    let view = node_view(&hub, "node-a").await?;
    assert_eq!(view["draining"], false, "{view}");
    assert_eq!(view["resources"], json!([]), "{view}");
    assert!(FakeNode::connect(&hub.hub.node_url(), old).await?.is_err());
    let mut node = connect(&hub, NodeSpec::new(token, node_info(&[]))).await?;
    assert!(node.welcome.accepts_new_work);
    let job = dispatch_to(&hub, "node-a").await?;
    assert_eq!(start_job(&mut node).await?.job.get(), job);
    hub.shutdown().await
}

/// The board's cookie cannot manage nodes, and a body that is not empty is refused.
#[tokio::test]
async fn node_management_is_for_the_token_only() -> TestResult {
    let hub = TestHub::start().await?;
    hub.provision("node-a").await?;
    let login = hub
        .api
        .client
        .get(hub.hub.board_login_url()?)
        .send()
        .await?;
    let cookie = login
        .headers()
        .get("set-cookie")
        .and_then(|c| c.to_str().ok())
        .and_then(|c| c.split(';').next())
        .ok_or("no cookie")?
        .to_owned();
    for path in ["", "/node-a/drain", "/node-a/resume", "/node-a/forget"] {
        let response = hub
            .api
            .client
            .post(hub.api.url(&format!("/api/v1/nodes{path}")))
            .header("cookie", &cookie)
            .header("origin", hub.hub.api_url())
            .json(&json!({ "name": "node-b" }))
            .send()
            .await?;
        assert_eq!(response.status().as_u16(), 403, "{path}");
    }
    let (status, body) = hub
        .api
        .post("/api/v1/nodes/node-a/drain", &json!({ "wait": true }))
        .await?;
    assert_eq!((status, &body["field"]), (400, &json!("wait")), "{body}");
    hub.shutdown().await
}

fn primary(percent: f64, credits: bool, resets_in_s: i64) -> RateLimitSnapshot {
    let now = Timestamp::now();
    let resets_at = Timestamp::from_unix_millis(
        i64::try_from(now.unix_millis()).unwrap_or(0) + resets_in_s * 1000,
    )
    .ok();
    RateLimitSnapshot {
        runtime: RuntimeId::Codex,
        limit_id: "primary".into(),
        plan: Some("pro".into()),
        window_minutes: Some(300),
        used: None,
        limit: None,
        used_percent: Some(percent),
        resets_at,
        observed_at: now,
        status: None,
        credits: Some(CreditsSnapshot {
            has_credits: credits,
            unlimited: false,
        }),
        spend_limit_reached: Some(false),
        main: Some(true),
    }
}

/// A node whose account is used up gets no job until the window resets; the job says so. One
/// with credits gets jobs, after the others.
#[tokio::test]
async fn quotas_decide_where_jobs_go() -> TestResult {
    let config = format!("{DEFAULT_CONFIG}\n[nodes.node-a]\npriority = 10\n");
    let hub = TestHub::start_with(&config).await?;
    let mut a = hub.node("node-a", node_info(&[])).await?;
    a.heartbeat_quota(vec![primary(100.0, false, 3)]).await?;
    common::eventually(|| async {
        let view = node_view(&hub, "node-a").await?;
        Ok((view["quota"][0]["state"] == "exhausted").then_some(()))
    })
    .await?;
    let first = hub.api.dispatch_ok("tester", "first").await?;
    let waiting = waits_for(&hub, first, "quota").await?;
    assert_eq!(waiting["node"], "node-a");
    assert!(waiting["resetsAt"].is_string(), "{waiting}");
    a.no_command(QUIET).await?;
    // It resets without another word from the node.
    assert_eq!(start_job(&mut a).await?.job.get(), first);

    // On credits: node-b comes first in spite of its lower priority; then node-a does run.
    let hub = hub.restart(&config).await?;
    let mut a = hub.node("node-c", node_info(&[])).await?;
    a.heartbeat_quota(vec![primary(100.0, true, 3600)]).await?;
    common::eventually(|| async {
        let view = node_view(&hub, "node-c").await?;
        Ok((view["quota"][0]["state"] == "credits_only").then_some(()))
    })
    .await?;
    let mut b = hub.node("node-b", node_info(&[])).await?;
    let second = hub.api.dispatch_ok("tester", "second").await?;
    assert_eq!(start_job(&mut b).await?.job.get(), second);
    let third = hub.api.dispatch_ok("tester", "third").await?;
    assert_eq!(start_job(&mut a).await?.job.get(), third);
    hub.shutdown().await
}

/// What a job used up is known before the next heartbeat and after a restart of the hub, so
/// the node does not get the next job in between.
#[tokio::test]
async fn a_quota_reported_by_an_event_counts_at_once_and_after_a_restart() -> TestResult {
    let hub = TestHub::start().await?;
    let mut a = hub.node("node-a", node_info(&[])).await?;
    let acked = a
        .events(vec![KnownEvent::RateLimit(RateLimitEvent {
            job: None,
            attempt: None,
            lease_epoch: None,
            snapshot: primary(100.0, false, 3600),
        })])
        .await?;
    a.spec.highest_seq = Some(acked);
    a.spec.acked_seq = Some(acked);
    let job = hub.api.dispatch_ok("tester", "x").await?;
    waits_for(&hub, job, "quota").await?;
    let hub = hub.restart(DEFAULT_CONFIG).await?;
    let mut a = connect(&hub, a.spec.clone()).await?;
    a.no_command(QUIET).await?;
    waits_for(&hub, job, "quota").await?;
    // The node knows better.
    a.heartbeat_quota(vec![primary(1.0, false, 3600)]).await?;
    assert_eq!(start_job(&mut a).await?.job.get(), job);
    hub.shutdown().await
}
