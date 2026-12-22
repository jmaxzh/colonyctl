//! Delivery and execution guarantees across failures (M1a acceptance): hub restarts and
//! a dropped connection during a job lose and duplicate no event and never run the job
//! twice; a hard-killed node takes its agent's process tree with it and reports the
//! attempt lost after it restarts, without running it again.

use std::collections::BTreeMap;
use std::time::Duration;

use colonyctl_testkit::{
    TEST_AGENT, TestCluster, TestResult, eventually, fake_codex, hub_config, process_alive,
    test_node,
};
use serde_json::{Value, json};

/// Waits until the job has more than `count` steps and returns how many it has.
async fn steps_beyond(cluster: &TestCluster, job: u64, count: usize) -> TestResult<usize> {
    let api = cluster.api()?;
    eventually(Duration::from_secs(30), || {
        let api = api.clone();
        async move {
            let steps = api.steps(job).await.ok()?.len();
            (steps > count).then_some(steps)
        }
    })
    .await
}

/// The fake-codex processes started for `job`, from fake-codex's log.
fn agent_starts(cluster: &TestCluster, job: u64) -> Vec<Value> {
    let id = job.to_string();
    cluster
        .fake_codex_log()
        .into_iter()
        .filter(|entry| entry["argv"].is_array() && entry["env"]["COLONYCTL_JOB_ID"] == id.as_str())
        .collect()
}

/// How many `turn/start` requests fake-codex received.
fn turn_starts(cluster: &TestCluster) -> usize {
    cluster
        .fake_codex_log()
        .iter()
        .filter(|entry| entry["recv"]["method"] == "turn/start")
        .count()
}

#[tokio::test]
async fn hub_restarts_and_a_dropped_connection_lose_and_repeat_nothing() -> TestResult {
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
    let mut steps = steps_beyond(&cluster, job, 2).await?;

    // The hub crashes (in-process: `HubHandle::crash`) and comes back on the same data
    // directory.
    cluster.restart_hub(false).await?;
    cluster.node_online().await?;
    steps = steps_beyond(&cluster, job, steps).await?;

    // The hub stops cleanly and comes back.
    cluster.restart_hub(true).await?;
    cluster.node_online().await?;
    steps = steps_beyond(&cluster, job, steps).await?;

    // The connection drops; the node reconnects.
    cluster.drop_node_connection();
    steps_beyond(&cluster, job, steps).await?;

    std::fs::write(cluster.codex_home().join("release"), "")?;
    let api = cluster.api()?;
    let view = api.finished(job).await?;
    assert_eq!(view["outcome"], "completed", "{view}");
    assert_eq!(view["attempts"], 1, "{view}");

    // Every event the node committed reaches the hub exactly once.
    let (stream, last_seq) = eventually(Duration::from_secs(30), || async {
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
    assert_eq!(
        per_stream[&stream],
        (last_seq, last_seq, last_seq),
        "every seq from 1 to {last_seq} stored exactly once"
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
    assert_eq!(steps_stored, step_events);
    drop(hub);

    // The job ran exactly once.
    assert_eq!(agent_starts(&cluster, job).len(), 1);
    assert_eq!(turn_starts(&cluster), 1);

    cluster.shutdown().await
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
        let agent = agent_starts(&cluster, job).first()?["pid"].as_u64()?;
        let grandchild = std::fs::read_to_string(cluster.codex_home().join("grandchild.pid"))
            .ok()?
            .trim()
            .parse::<u32>()
            .ok()?;
        Some((u32::try_from(agent).ok()?, grandchild))
    })
    .await?;
    assert!(process_alive(agent) && process_alive(grandchild));

    node.kill()?;
    let killed_at = std::time::Instant::now();
    eventually(
        Duration::from_secs(10).saturating_sub(killed_at.elapsed()),
        || async { (!process_alive(agent) && !process_alive(grandchild)).then_some(()) },
    )
    .await
    .map_err(|e| {
        format!("fake-codex {agent} or its grandchild {grandchild} survived the node: {e}")
    })?;

    // The node comes back: the attempt is reported lost and never runs again.
    let mut node = cluster.spawn_node(&test_node!())?;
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
    // The hub applied every event of the job before its end.
    let hub = cluster.hub_db()?;
    let (finished_at, last_other): (i64, i64) = hub.query_row(
        "SELECT (SELECT id FROM node_events WHERE job = ?1 AND kind = 'job_finished'),
                (SELECT max(id) FROM node_events WHERE job = ?1 AND kind <> 'job_finished')",
        [job as i64],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    assert!(last_other < finished_at, "{last_other} >= {finished_at}");
    drop(hub);

    cluster.shutdown().await
}
