//! End-to-end tests: a hub and a node in this process, the Codex runtime running
//! `fake-codex`. No network, no Codex installation, no login.

use std::process::Command;
use std::time::Duration;

use colonyctl_testkit::{
    FAKE_CODEX_VERSION, TEST_AGENT, TestCluster, TestResult, eventually, fake_codex,
    hub_config, node_config, process_alive,
};
use serde_json::json;

#[test]
fn fake_codex_reports_its_version() -> TestResult {
    let output = Command::new(fake_codex!()).arg("--version").output()?;
    assert!(output.status.success());
    assert_eq!(
        String::from_utf8(output.stdout)?.trim(),
        format!("codex-cli {FAKE_CODEX_VERSION}")
    );
    Ok(())
}

#[test]
fn the_test_configurations_are_valid() -> TestResult {
    let hub = hub_config()?;
    assert!(hub.agents.keys().any(|name| name.as_str() == TEST_AGENT));
    node_config(&std::env::temp_dir()).validate()?;
    Ok(())
}

#[tokio::test]
async fn hub_and_node_start_and_stop() -> TestResult {
    let cluster = TestCluster::start(&fake_codex!()).await?;
    assert_ne!(cluster.hub()?.api_addr().port(), 0);
    assert_ne!(cluster.hub()?.node_addr().port(), 0);
    assert!(!cluster.api_token()?.is_empty());
    let login = cluster.hub()?.board_login_url()?;
    assert!(login.starts_with(&format!("{}/board/login?code=", cluster.hub()?.api_url())));
    cluster.shutdown().await
}

/// A job stopped while it runs ends as `stopped`, and neither fake-codex nor the
/// grandchild it started is alive 10 seconds later.
#[tokio::test]
async fn a_stopped_job_leaves_no_process_behind() -> TestResult {
    let cluster = TestCluster::start(&fake_codex!()).await?;
    std::fs::write(
        cluster.fake_codex_scenario(),
        json!({"scenario": "until-interrupted", "grandchild": true}).to_string(),
    )?;
    cluster.node_online().await?;
    let api = cluster.api()?;
    let repo = cluster.workspace().join("repo");
    std::fs::create_dir_all(&repo)?;

    let job = api
        .dispatch(TEST_AGENT, "Run forever.", &repo, json!({}))
        .await?;
    api.job_until(job, |v| v["state"] == "running").await?;
    let (agent, grandchild) = agent_pids(&cluster).await?;
    assert!(process_alive(agent) && process_alive(grandchild));

    let (status, answer) = api
        .post(
            &format!("/api/v1/jobs/{job}/stop"),
            &json!({"reason": "test"}),
        )
        .await?;
    assert_eq!(status, 200, "{answer}");
    let stopped_at = std::time::Instant::now();
    let view = api.finished(job).await?;
    assert_eq!(view["outcome"], "stopped", "{view}");
    assert_eq!(view["stop"]["reason"], "test", "{view}");
    eventually(
        Duration::from_secs(10).saturating_sub(stopped_at.elapsed()),
        || async { (!process_alive(agent) && !process_alive(grandchild)).then_some(()) },
    )
    .await
    .map_err(|e| format!("fake-codex {agent} or its grandchild {grandchild} still runs: {e}"))?;

    cluster.shutdown().await
}

/// The pids of the job's fake-codex (from its log) and of its grandchild.
async fn agent_pids(cluster: &TestCluster) -> TestResult<(u32, u32)> {
    eventually(Duration::from_secs(30), || async {
        let agent = cluster
            .fake_codex_log()
            .iter()
            .rev()
            .find(|entry| entry["env"]["COLONYCTL_JOB_ID"].is_string())
            .and_then(|entry| entry["pid"].as_u64())?;
        let grandchild = std::fs::read_to_string(cluster.codex_home().join("grandchild.pid"))
            .ok()?
            .trim()
            .parse::<u32>()
            .ok()?;
        Some((u32::try_from(agent).ok()?, grandchild))
    })
    .await
}
