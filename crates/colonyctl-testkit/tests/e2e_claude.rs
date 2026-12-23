//! End-to-end tests of Claude Code jobs: a hub and a node in this process, the node's
//! Claude Code runtime running `fake-claude`. No real `claude` CLI (ADR 0018), no network,
//! no login.

use std::time::Duration;

use colonyctl_platform::ProcessIdentity;
use colonyctl_testkit::{
    CLAUDE_AGENT, TestCluster, TestResult, eventually, fake_claude, fake_codex, grandchild_process,
    logged_process, write_fake_claude_scenario,
};
use serde_json::{Value, json};

/// The job's fake-claude (its start entry carries the job id).
fn job_entries(cluster: &TestCluster) -> Vec<Value> {
    cluster
        .fake_claude_log()
        .into_iter()
        .filter(|entry| entry["env"]["COLONYCTL_JOB_ID"].is_string())
        .collect()
}

/// A Claude Code job dispatched through the API runs to the end: steps of every kind
/// (a subagent's with their parent call), the final message, the token totals from
/// `modelUsage`, the structured verdict and the raw archive.
#[tokio::test]
async fn a_claude_job_runs_to_completion() -> TestResult {
    let cluster = TestCluster::start_with_claude(&fake_codex!(), &fake_claude!()).await?;
    write_fake_claude_scenario(&cluster.claude_config_dir(), "tools")?;
    cluster.node_online().await?;
    let api = cluster.api()?;
    let repo = cluster.workspace().join("repo");
    std::fs::create_dir_all(&repo)?;

    let job = api
        .dispatch(CLAUDE_AGENT, "Fix the form.", &repo, json!({}))
        .await?;
    let view = api.finished(job).await?;
    assert_eq!(view["outcome"], "completed", "{view}");
    assert_eq!(view["verdict"], "passed", "{view}");
    assert_eq!(view["untrusted"]["verdictSummary"], "fixed", "{view}");
    let final_message = view["untrusted"]["finalMessage"]
        .as_str()
        .unwrap_or_default();
    assert_eq!(final_message, "Fixed it.", "{view}");
    // The result's modelUsage summed over the two models.
    assert_eq!(view["tokens"]["inputUncached"], 1900, "{view}");
    assert_eq!(view["tokens"]["output"], 510, "{view}");

    let steps = api.steps(job).await?;
    let kinds: Vec<&str> = steps
        .iter()
        .filter_map(|s| s["untrusted"]["kind"].as_str())
        .collect();
    for kind in [
        "lifecycle",
        "message",
        "tool_call",
        "tool_result",
        "file_change",
        "plan",
        "usage",
    ] {
        assert!(kinds.contains(&kind), "no {kind} step in {kinds:?}");
    }
    let subagent: i64 = cluster.hub_db()?.query_row(
        "SELECT count(*) FROM steps WHERE job = ?1 AND parent_call_id = 'toolu_6'",
        [job as i64],
        |row| row.get(0),
    )?;
    assert_eq!(subagent, 3);

    // The prompt went to stdin, the session id was chosen up front.
    let entries = job_entries(&cluster);
    assert_eq!(entries.len(), 1);
    let argv = entries[0]["argv"].as_array().cloned().unwrap_or_default();
    assert!(!argv.iter().any(|a| a == "Fix the form."), "{argv:?}");
    let session: String = cluster.hub_db()?.query_row(
        "SELECT session_id FROM attempts WHERE job = ?1",
        [job as i64],
        |row| row.get(0),
    )?;
    let position = argv
        .iter()
        .position(|a| a == "--session-id")
        .ok_or("no --session-id")?;
    assert_eq!(argv[position + 1], json!(session));

    // The raw archive arrives as a blob.
    eventually(Duration::from_secs(30), || async {
        let db = cluster.hub_db().ok()?;
        db.query_row(
            "SELECT count(*) FROM artifacts WHERE job = ?1 AND kind = 'raw_output'",
            [job as i64],
            |row| row.get::<_, i64>(0),
        )
        .ok()
        .filter(|n| *n == 1)
    })
    .await
    .map_err(|e| format!("no raw_output artifact: {e}"))?;
    cluster.shutdown().await
}

/// A stopped Claude Code job ends as `stopped` after the interrupt control request, and
/// neither fake-claude nor the grandchild it started is alive 10 seconds later.
#[tokio::test]
async fn a_stopped_claude_job_leaves_no_process_behind() -> TestResult {
    let cluster = TestCluster::start_with_claude(&fake_codex!(), &fake_claude!()).await?;
    std::fs::write(
        cluster.claude_config_dir().join("fake-claude.json"),
        json!({"scenario": "until-interrupted", "grandchild": true}).to_string(),
    )?;
    cluster.node_online().await?;
    let api = cluster.api()?;
    let repo = cluster.workspace().join("repo");
    std::fs::create_dir_all(&repo)?;

    let job = api
        .dispatch(CLAUDE_AGENT, "Run forever.", &repo, json!({}))
        .await?;
    api.job_until(job, |v| v["state"] == "running").await?;
    let (agent, grandchild) = agent_processes(&cluster).await?;
    assert!(agent.is_running() && grandchild.is_running());

    let (status, answer) = api
        .post(
            &format!("/api/v1/jobs/{job}/stop"),
            &json!({"reason": "test"}),
        )
        .await?;
    assert_eq!(status, 200, "{answer}");
    let stopped_at = std::time::Instant::now();
    eventually(
        Duration::from_secs(10).saturating_sub(stopped_at.elapsed()),
        || async { (!agent.is_running() && !grandchild.is_running()).then_some(()) },
    )
    .await
    .map_err(|e| format!("fake-claude or its grandchild still runs after the stop: {e}"))?;
    let view = api.finished(job).await?;
    assert_eq!(view["outcome"], "stopped", "{view}");
    // The interrupt reached Claude Code.
    let interrupts = cluster
        .fake_claude_log()
        .iter()
        .filter(|entry| entry["recv"]["type"] == "control_request")
        .count();
    assert_eq!(interrupts, 1);
    cluster.shutdown().await
}

/// The job's fake-claude (from its log) and its grandchild.
async fn agent_processes(cluster: &TestCluster) -> TestResult<(ProcessIdentity, ProcessIdentity)> {
    eventually(Duration::from_secs(30), || async {
        let agent = job_entries(cluster).last().and_then(logged_process)?;
        Some((agent, grandchild_process(&cluster.claude_config_dir())?))
    })
    .await
}

/// `system/init` lists an MCP server that is not the job's: the attempt ends as
/// `infra_error` naming it. The node sends the prompt without waiting for `system/init`;
/// when the prompt went out first, the turn was interrupted.
#[tokio::test]
async fn an_isolation_failure_ends_the_claude_job_as_infra_error() -> TestResult {
    let cluster = TestCluster::start_with_claude(&fake_codex!(), &fake_claude!()).await?;
    write_fake_claude_scenario(&cluster.claude_config_dir(), "extra-mcp")?;
    cluster.node_online().await?;
    let api = cluster.api()?;
    let repo = cluster.workspace().join("repo");
    std::fs::create_dir_all(&repo)?;

    let job = api
        .dispatch(CLAUDE_AGENT, "Do it.", &repo, json!({}))
        .await?;
    let view = api.finished(job).await?;
    assert_eq!(view["outcome"], "infra_error", "{view}");
    assert_eq!(view["attempts"], 1, "{view}");
    let error = view["untrusted"]["error"].as_str().unwrap_or_default();
    assert!(
        error.contains("not part of the job") && error.contains("github"),
        "{error}"
    );
    let received: Vec<Value> = cluster
        .fake_claude_log()
        .into_iter()
        .filter_map(|entry| entry["recv"]["type"].as_str().map(str::to_owned))
        .map(Value::String)
        .collect();
    match received.iter().position(|kind| kind == "user") {
        None => {}
        Some(prompt) => assert!(
            received[prompt..]
                .iter()
                .any(|kind| kind == "control_request"),
            "the prompt went out but no interrupt followed: {received:?}"
        ),
    }
    cluster.shutdown().await
}
