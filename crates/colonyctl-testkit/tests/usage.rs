//! End to end: a Codex job's usage of record comes from its rollout file, which the node
//! uploads and reads after the job ended, and the hub reconciles it with the protocol
//! totals and matches the job's telemetry to it (`docs/data-model.md` §4).

use std::time::Duration;

use colonyctl_testkit::{
    TEST_AGENT, TestCluster, TestResult, eventually, fake_codex, write_fake_codex_scenario,
};
use serde_json::{Value, json};

/// How long to wait for what arrives after the telemetry endpoint closed (10 s after the
/// end).
const AFTER_CLOSE: Duration = Duration::from_secs(60);

/// `usage_reconciled` and `usage_mismatch_json` of the job's first attempt.
fn result(cluster: &TestCluster, job: u64) -> Option<(Option<i64>, Option<Value>)> {
    let (reconciled, details): (Option<i64>, Option<String>) = cluster
        .hub_db()
        .ok()?
        .query_row(
            "SELECT usage_reconciled, usage_mismatch_json FROM attempts
              WHERE job = ?1 AND attempt = 1",
            [job as i64],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .ok()?;
    Some((
        reconciled,
        details.and_then(|d| serde_json::from_str(&d).ok()),
    ))
}

/// `source, role, the source of the row it matches, input_uncached, output` of the job's
/// usage rows, by source and request id.
type UsageRow = (String, String, Option<String>, i64, i64);

fn usage_rows(cluster: &TestCluster, job: u64) -> Option<Vec<UsageRow>> {
    let db = cluster.hub_db().ok()?;
    let mut select = db
        .prepare(
            "SELECT u.source, u.role, m.source, u.input_uncached, u.output
               FROM usage_requests u LEFT JOIN usage_requests m ON m.id = u.matches
              WHERE u.job = ?1 ORDER BY u.source, u.request_id",
        )
        .ok()?;
    let rows = select
        .query_map([job as i64], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
        })
        .ok()?
        .collect::<Result<Vec<_>, _>>()
        .ok()?;
    Some(rows)
}

/// Dispatches a job to `cluster` with fake-codex's `scenario` and waits until it finished.
async fn run(cluster: &TestCluster, scenario: &str) -> TestResult<u64> {
    write_fake_codex_scenario(&cluster.codex_home(), scenario)?;
    cluster.node_online().await?;
    let api = cluster.api()?;
    let repo = cluster.workspace().join("repo");
    std::fs::create_dir_all(&repo)?;
    let job = api
        .dispatch(TEST_AGENT, "Run the tests.", &repo, json!({}))
        .await?;
    let view = api.finished(job).await?;
    assert_eq!(view["outcome"], "completed", "{view}");
    Ok(job)
}

/// The rollout records are the usage of record and add up to the totals; once the
/// telemetry endpoint closed, the telemetry requests that match them become cross-checks
/// and the background request stays auxiliary.
#[tokio::test]
async fn a_codex_job_reconciles_its_rollout_and_matches_its_telemetry() -> TestResult {
    let cluster = TestCluster::start(&fake_codex!()).await?;
    let job = run(&cluster, "success").await?;
    let (reconciled, details) = eventually(AFTER_CLOSE, || async {
        result(&cluster, job)
            .filter(|(_, d)| d.as_ref().is_some_and(|d| d["telemetry"].is_object()))
    })
    .await
    .map_err(|e| format!("{e}: {:?}", result(&cluster, job)))?;
    assert_eq!(reconciled, Some(1), "{details:?}");
    let details = details.ok_or("no details")?;
    assert_eq!(details["telemetry"], json!({"matched": 2, "unmatched": 1}));
    assert_eq!(details["totalsLag"], 0);
    assert_eq!(details["rolloutAddsUp"], true);
    assert_eq!(
        details["sources"]["codex_rollout"],
        json!({"records": 2, "rows": 2, "dropped": 0})
    );
    let rollout = Some("codex_rollout".to_owned());
    let row = |source: &str, role: &str, matches: Option<String>, input, output| {
        (source.to_owned(), role.to_owned(), matches, input, output)
    };
    assert_eq!(
        usage_rows(&cluster, job).ok_or("no usage rows")?,
        vec![
            row("codex_rollout", "authoritative", None, 800, 50),
            row("codex_rollout", "authoritative", None, 700, 30),
            row("otel", "auxiliary", None, 2, 0),
            row("otel", "cross_check", rollout.clone(), 800, 50),
            row("otel", "cross_check", rollout, 700, 30),
        ]
    );
    let view = cluster.api()?.job(job).await?;
    assert_eq!(
        view["usage"],
        json!({"source": "per_request", "reconciled": true})
    );
    assert_eq!(view["tokens"]["inputUncached"], 1500);
    assert_eq!(view["tokens"]["output"], 80);
    cluster.shutdown().await
}

/// A rollout that does not add up is recorded as a mismatch, with the differences.
#[tokio::test]
async fn a_rollout_that_does_not_add_up_is_a_mismatch() -> TestResult {
    let cluster = TestCluster::start(&fake_codex!()).await?;
    let job = run(&cluster, "rollout-mismatch").await?;
    let (reconciled, details) = eventually(AFTER_CLOSE, || async {
        result(&cluster, job).filter(|(r, _)| r.is_some())
    })
    .await?;
    assert_eq!(reconciled, Some(0), "{details:?}");
    let details = details.ok_or("no details")?;
    assert_eq!(
        details["classes"]["output"],
        json!({"authoritative": 73, "totals": 80, "difference": -7})
    );
    assert_eq!(details["classes"]["inputUncached"]["difference"], 0);
    assert_eq!(details["rolloutAddsUp"], false);
    assert_eq!(details["totalsLag"], Value::Null);
    let view = cluster.api()?.job(job).await?;
    assert_eq!(view["usage"]["reconciled"], false);
    cluster.shutdown().await
}

/// An attempt whose rollout never reached the hub (as for M1a's jobs, whose hub collected
/// only the raw output) gets its usage when the node connects again: the hub asks for the
/// missing transcript, and the node uploads and reads the rollout it still has.
#[tokio::test]
async fn an_attempt_without_its_rollout_gets_its_usage_on_a_later_connection() -> TestResult {
    let mut cluster = TestCluster::start(&fake_codex!()).await?;
    let job = run(&cluster, "success").await?;
    // Everything arrived, the telemetry too.
    eventually(AFTER_CLOSE, || async {
        result(&cluster, job)
            .filter(|(_, d)| d.as_ref().is_some_and(|d| d["telemetry"].is_object()))
    })
    .await?;

    // The hub as M1a left it: the raw output and the totals, no transcript, no usage.
    cluster.stop_hub(true).await?;
    {
        let db = rusqlite::Connection::open(cluster.data_dir().join("colonyctl.db"))?;
        db.execute_batch(&format!(
            "DELETE FROM artifacts WHERE job = {job} AND kind = 'transcript';
             DELETE FROM usage_requests WHERE job = {job};
             DELETE FROM usage_sources WHERE job = {job};
             UPDATE attempts SET usage_reconciled = NULL, usage_mismatch_json = NULL
              WHERE job = {job};"
        ))?;
    }
    cluster.start_hub_again().await?;

    let (reconciled, details) = eventually(AFTER_CLOSE, || async {
        result(&cluster, job).filter(|(r, _)| r.is_some())
    })
    .await?;
    assert_eq!(reconciled, Some(1), "{details:?}");
    let rows = usage_rows(&cluster, job).ok_or("no usage rows")?;
    assert_eq!(rows.len(), 2, "{rows:?}");
    assert!(
        rows.iter()
            .all(|r| r.0 == "codex_rollout" && r.1 == "authoritative")
    );
    let transcripts = cluster.hub_db()?.query_row(
        "SELECT count(*) FROM artifacts WHERE job = ?1 AND kind = 'transcript'",
        [job as i64],
        |r| r.get::<_, i64>(0),
    )?;
    assert_eq!(transcripts, 1);
    let view = cluster.api()?.job(job).await?;
    assert_eq!(
        view["usage"],
        json!({"source": "per_request", "reconciled": true})
    );
    cluster.shutdown().await
}
