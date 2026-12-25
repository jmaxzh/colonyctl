//! Delivery and execution guarantees across failures (M1a acceptance): a hub process killed
//! hard twice while it applies events and a dropped connection during a job lose and
//! duplicate no event and never run the job twice; a hard-killed node takes its agent's
//! process tree with it and reports the attempt lost after it restarts, without running it
//! again.

use std::collections::BTreeMap;
use std::time::Duration;

use colonyctl_platform::ProcessIdentity;
use colonyctl_testkit::{
    TEST_AGENT, TestCluster, TestResult, eventually, fake_codex, grandchild_process, hub_config,
    logged_process, running_process, test_hub, test_node,
};
use serde_json::{Value, json};

/// How many thinking steps fake-codex reports every 100 ms: a steady stream of events.
const STEPS_PER_TICK: u32 = 50;

/// How many events the node holds back while the hub is down: several event batches
/// (128 events each), so that the hub is still applying them when it is killed.
const BACKLOG: i64 = 2000;

/// The fake-codex processes started for `job`, from fake-codex's log.
fn agent_starts(cluster: &TestCluster, job: u64) -> Vec<Value> {
    let id = job.to_string();
    cluster
        .fake_codex_log()
        .into_iter()
        .filter(|entry| entry["argv"].is_array() && entry["env"]["COLONYCTL_JOB_ID"] == id.as_str())
        .collect()
}

/// The hub process that runs now.
fn hub_process(cluster: &TestCluster) -> TestResult<ProcessIdentity> {
    running_process(cluster.hub_pid()?).ok_or_else(|| "the hub process is not running".into())
}

/// How many `turn/start` requests fake-codex received.
fn turn_starts(cluster: &TestCluster) -> usize {
    cluster
        .fake_codex_log()
        .iter()
        .filter(|entry| entry["recv"]["method"] == "turn/start")
        .count()
}

/// The highest `seq` of the node's events stored in `colonyctl.db` (0 for none). Works
/// while the hub runs and after it was killed.
fn hub_stored_seq(db: &rusqlite::Connection) -> TestResult<i64> {
    Ok(db.query_row(
        "SELECT coalesce(max(seq), 0) FROM node_events WHERE node = 'local'",
        [],
        |r| r.get(0),
    )?)
}

/// The last `seq` the node committed to its outbox.
fn node_committed_seq(cluster: &TestCluster) -> TestResult<i64> {
    Ok(cluster
        .node_db()?
        .query_row("SELECT next_seq - 1 FROM node_identity", [], |r| r.get(0))?)
}

/// While the hub is down: waits until the node has committed [`BACKLOG`] events more than
/// the hub stored, and returns what the hub stored and the last `seq` of the backlog.
async fn wait_for_backlog(cluster: &TestCluster) -> TestResult<(i64, i64)> {
    let stored = hub_stored_seq(&cluster.hub_db()?)?;
    let committed = eventually(Duration::from_secs(60), || async {
        let committed = node_committed_seq(cluster).ok()?;
        (committed - stored >= BACKLOG).then_some(committed)
    })
    .await
    .map_err(|e| format!("no backlog of {BACKLOG} events: {e}"))?;
    Ok((stored, committed))
}

/// Starts the hub again and returns once it has stored more of the node's events than
/// `stored`: it is applying the backlog.
async fn start_hub_and_wait_until_applying(
    cluster: &mut TestCluster,
    stored: i64,
) -> TestResult<rusqlite::Connection> {
    cluster.start_hub_again().await?;
    let db = cluster.hub_db()?;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
    while hub_stored_seq(&db)? <= stored {
        if tokio::time::Instant::now() >= deadline {
            return Err("the hub did not start applying the backlog".into());
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    Ok(db)
}

/// During one job, the hub (`test-hub`, a process of its own) stops cleanly once, is killed
/// hard twice (`TerminateProcess`, `SIGKILL`) and loses the node's connection once, each
/// time while it applies a backlog of events that piled up while it was down: every event
/// the node committed is stored exactly once and the job runs once. The hub applies the
/// backlog in transactions of up to 128 events, back to back, so a kill almost always cuts
/// one off, which [`colonyctl_hub::HubHandle::crash`] in the test process cannot do: a hub
/// that stored a batch in one transaction and applied it in a second one fails this test,
/// but not a test that crashes the hub in-process.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hub_kills_and_a_dropped_connection_lose_and_repeat_nothing() -> TestResult {
    let mut cluster =
        TestCluster::start_with_hub_process(&fake_codex!(), &test_hub!(), hub_config()?).await?;
    std::fs::write(
        cluster.fake_codex_scenario(),
        json!({"scenario": "until-released", "stepsPerTick": STEPS_PER_TICK}).to_string(),
    )?;
    cluster.node_online().await?;
    let mut hubs = vec![hub_process(&cluster)?];
    let repo = cluster.workspace().join("repo");
    std::fs::create_dir_all(&repo)?;
    let job = cluster
        .api()?
        .dispatch(TEST_AGENT, "Test until released.", &repo, json!({}))
        .await?;
    cluster
        .api()?
        .job_until(job, |v| v["state"] == "running")
        .await?;

    // The hub stops cleanly while the job runs; events pile up in the node's outbox.
    cluster.stop_hub(true).await?;
    // Twice: the hub comes back and is killed hard while it applies the backlog.
    for kill in 1..=2 {
        let (stored, backlog_end) = wait_for_backlog(&cluster).await?;
        let db = start_hub_and_wait_until_applying(&mut cluster, stored).await?;
        hubs.push(hub_process(&cluster)?);
        cluster.stop_hub(false).await?;
        let at_kill = hub_stored_seq(&db)?;
        assert!(
            stored < at_kill && at_kill < backlog_end,
            "kill {kill}: the hub had stored up to seq {at_kill}, not between {stored} and {backlog_end}"
        );
    }
    // The hub comes back; the connection drops while it applies the backlog.
    let (stored, backlog_end) = wait_for_backlog(&cluster).await?;
    let db = start_hub_and_wait_until_applying(&mut cluster, stored).await?;
    hubs.push(hub_process(&cluster)?);
    cluster.drop_node_connection();
    let at_drop = hub_stored_seq(&db)?;
    assert!(
        at_drop < backlog_end,
        "the hub had stored up to seq {at_drop} of {backlog_end} when the connection dropped"
    );
    drop(db);
    cluster.node_online().await?;

    std::fs::write(cluster.codex_home().join("release"), "")?;
    let api = cluster.api()?;
    let view = api.finished(job).await?;
    assert_eq!(view["outcome"], "completed", "{view}");
    assert_eq!(view["attempts"], 1, "{view}");

    // Every event the node committed reaches the hub exactly once.
    let (stream, last_seq) = eventually(Duration::from_secs(60), || async {
        let node = cluster.node_db().ok()?;
        let (stream, next, acked): (String, i64, i64) = node
            .query_row(
                "SELECT stream_id, next_seq, acked_seq FROM node_identity",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .ok()?;
        (acked == next - 1).then_some((stream, acked))
    })
    .await
    .map_err(|e| format!("the node's outbox was not acknowledged completely: {e}"))?;
    let hub = cluster.hub_db()?;
    let mut per_stream: BTreeMap<String, (i64, i64, i64)> = BTreeMap::new();
    {
        let mut stmt = hub.prepare(
            "SELECT stream_id, count(*), count(DISTINCT seq), max(seq) FROM node_events
              WHERE node = 'local' GROUP BY stream_id",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((r.get::<_, String>(0)?, (r.get(1)?, r.get(2)?, r.get(3)?)))
        })?;
        for row in rows {
            let (stream, counts) = row?;
            per_stream.insert(stream, counts);
        }
    }
    assert_eq!(
        per_stream.keys().collect::<Vec<_>>(),
        vec![&stream],
        "one stream"
    );
    // The end of the job's telemetry may add events after the node's position was read.
    let (stored, distinct, highest) = per_stream[&stream];
    assert!(
        stored == highest && distinct == highest && highest >= last_seq,
        "not every seq from 1 to at least {last_seq} is stored exactly once: \
         {stored} rows, {distinct} different, up to {highest}"
    );
    let gaps: i64 = hub.query_row("SELECT count(*) FROM node_stream_gaps", [], |r| r.get(0))?;
    assert_eq!(gaps, 0);
    let steps_stored: i64 = hub.query_row(
        "SELECT count(*) FROM steps WHERE job = ?1",
        [job as i64],
        |r| r.get(0),
    )?;
    let step_events: i64 = hub.query_row(
        "SELECT count(*) FROM node_events WHERE job = ?1 AND kind = 'step'",
        [job as i64],
        |r| r.get(0),
    )?;
    assert_eq!(
        steps_stored, step_events,
        "every step event stored was applied"
    );
    drop(hub);

    // The job ran exactly once.
    let starts = agent_starts(&cluster, job);
    assert_eq!(starts.len(), 1);
    assert_eq!(turn_starts(&cluster), 1);
    let agent = logged_process(&starts[0]).ok_or("fake-codex logged no pid and start time")?;

    cluster.shutdown().await?;
    // Nothing is left behind: every hub process and the agent are gone.
    for process in hubs.into_iter().chain([agent]) {
        assert!(
            !process.is_running(),
            "process {} is still running",
            process.pid
        );
    }
    Ok(())
}

#[tokio::test]
async fn a_hard_killed_node_takes_the_agent_tree_with_it_and_reports_it_lost() -> TestResult {
    let cluster = TestCluster::start_hub_only(&fake_codex!(), hub_config()?).await?;
    std::fs::write(
        cluster.fake_codex_scenario(),
        json!({"scenario": "until-interrupted", "grandchild": true}).to_string(),
    )?;
    let mut node = cluster.spawn_node(&test_node!())?;
    cluster.node_online().await?;
    let api = cluster.api()?;
    let repo = cluster.workspace().join("repo");
    std::fs::create_dir_all(&repo)?;
    let job = api
        .dispatch(TEST_AGENT, "Run forever.", &repo, json!({}))
        .await?;
    api.job_until(job, |v| v["state"] == "running").await?;
    let (agent, grandchild) = eventually(Duration::from_secs(30), || async {
        let agent = logged_process(agent_starts(&cluster, job).first()?)?;
        Some((agent, grandchild_process(&cluster.codex_home())?))
    })
    .await?;
    assert!(agent.is_running() && grandchild.is_running());

    // The tree ends with the node on Windows (its Job Object closes); on macOS and Linux
    // the node kills the recorded process group when it starts again (architecture §7).
    let tree_gone = |since: std::time::Instant, when: &'static str| async move {
        eventually(
            Duration::from_secs(10).saturating_sub(since.elapsed()),
            || async { (!agent.is_running() && !grandchild.is_running()).then_some(()) },
        )
        .await
        .map_err(|e| {
            format!(
                "fake-codex {} or its grandchild {} survived {when}: {e}",
                agent.pid, grandchild.pid
            )
        })
    };
    node.kill()?;
    if cfg!(windows) {
        tree_gone(std::time::Instant::now(), "the node").await?;
    }

    // The node comes back: the attempt is reported lost and never runs again.
    let mut node = cluster.spawn_node(&test_node!())?;
    if !cfg!(windows) {
        tree_gone(std::time::Instant::now(), "the node's restart").await?;
    }
    let view = api.finished(job).await?;
    assert_eq!(view["outcome"], "lost", "{view}");
    assert_eq!(view["attempts"], 1, "{view}");
    // Online means the node finished its crash recovery and reconciled with the hub.
    cluster.node_online().await?;
    assert_eq!(api.job(job).await?["attempts"], 1);
    assert_eq!(agent_starts(&cluster, job).len(), 1);
    assert_eq!(turn_starts(&cluster), 1);

    node.stop(Duration::from_secs(30))?;
    cluster.shutdown().await
}

/// A job that ends while the hub is down is finished by the hub only after its steps and
/// totals arrived: a waiter woken by the finish gets the final message. The backlog is
/// larger than one event batch, so the job's output cannot arrive with its end.
#[tokio::test]
async fn a_job_ending_while_the_hub_is_down_is_finished_with_its_final_message() -> TestResult {
    let mut cluster = TestCluster::start(&fake_codex!()).await?;
    std::fs::write(
        cluster.fake_codex_scenario(),
        json!({"scenario": "until-released"}).to_string(),
    )?;
    cluster.node_online().await?;
    let repo = cluster.workspace().join("repo");
    std::fs::create_dir_all(&repo)?;
    let job = cluster
        .api()?
        .dispatch(TEST_AGENT, "Test until released.", &repo, json!({}))
        .await?;
    cluster
        .api()?
        .job_until(job, |v| v["state"] == "running")
        .await?;

    cluster.stop_hub(false).await?;
    // More unsent events than one batch (128) holds.
    eventually(Duration::from_secs(60), || async {
        let node = cluster.node_db().ok()?;
        let unsent: i64 = node
            .query_row("SELECT count(*) FROM outbox", [], |r| r.get(0))
            .ok()?;
        (unsent > 150).then_some(())
    })
    .await?;
    std::fs::write(cluster.codex_home().join("release"), "")?;
    eventually(Duration::from_secs(30), || async {
        let node = cluster.node_db().ok()?;
        let finished: i64 = node
            .query_row(
                "SELECT count(*) FROM outbox WHERE kind = 'job_finished'",
                [],
                |r| r.get(0),
            )
            .ok()?;
        (finished == 1).then_some(())
    })
    .await?;

    cluster.start_hub_again().await?;
    let api = cluster.api()?;
    // A long wait, answered when the hub finishes the job.
    let (status, answer) = eventually(Duration::from_secs(30), || {
        let api = api.clone();
        async move {
            api.post("/api/v1/wait", &json!({"jobs": [job], "timeoutS": 60}))
                .await
                .ok()
                .filter(|(status, _)| *status == 200)
        }
    })
    .await?;
    assert_eq!(status, 200, "{answer}");
    let view = &answer["finished"][0];
    assert_eq!(view["outcome"], "completed", "{answer}");
    let message = view["untrusted"]["finalMessage"]
        .as_str()
        .unwrap_or_default();
    assert!(message.contains("released after"), "{answer}");
    assert!(view["tokens"].is_object(), "{answer}");
    // The hub applied every event the node committed for the job before its end ahead of
    // the end (protocol §6.2). Events committed after it, such as the telemetry the agent
    // flushes when it exits and the telemetry endpoint's `usage_summary`, may follow it.
    let hub = cluster.hub_db()?;
    let (finished_at, last_other): (i64, i64) = hub.query_row(
        "SELECT (SELECT id FROM node_events WHERE job = ?1 AND kind = 'job_finished'),
                (SELECT max(id) FROM node_events
                 WHERE job = ?1 AND kind <> 'job_finished'
                   AND seq < (SELECT seq FROM node_events WHERE job = ?1 AND kind = 'job_finished'))",
        [job as i64],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    assert!(last_other < finished_at, "{last_other} >= {finished_at}");
    drop(hub);

    cluster.shutdown().await
}
