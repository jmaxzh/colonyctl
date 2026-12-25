//! Quotas and the user's own plugins end to end: a hub, a node and fake-codex, which
//! answers `account/rateLimits/read` with what the test wrote.

use std::path::Path;
use std::time::Duration;

use colonyctl_protocol::Timestamp;
use colonyctl_protocol::config::HubConfig;
use colonyctl_protocol::domain::Permissions;
use colonyctl_testkit::{
    FAKE_CODEX_SCENARIO_FILE_NAME, TEST_AGENT, TestCluster, TestResult, eventually, fake_codex,
    hub_config, write_fake_codex_scenario,
};
use serde_json::{Value, json};

const WAIT: Duration = Duration::from_secs(30);

/// Makes fake-codex run `success` with an account whose main window is used up.
fn write_used_up(codex_home: &Path, has_credits: bool) -> TestResult {
    let resets_at = Timestamp::now().unix_millis() / 1000 + 3600;
    let text = json!({
        "scenario": "success",
        "rateLimits": {
            "limitId": "codex",
            "primary": { "usedPercent": 100, "windowDurationMins": 10080, "resetsAt": resets_at },
            "credits": { "hasCredits": has_credits, "unlimited": false },
            "spendControlReached": false,
            "rateLimitReachedType": "rate_limit_reached"
        }
    });
    std::fs::create_dir_all(codex_home)?;
    std::fs::write(
        codex_home.join(FAKE_CODEX_SCENARIO_FILE_NAME),
        text.to_string(),
    )?;
    Ok(())
}

/// A cluster whose node reads the quota `write_used_up` wrote when it starts, and a
/// repository to work in.
async fn cluster_used_up(has_credits: bool) -> TestResult<(TestCluster, std::path::PathBuf)> {
    let cluster = TestCluster::start_with_node(&fake_codex!(), hub_config()?, |_, codex_home| {
        write_used_up(codex_home, has_credits).unwrap_or_else(|e| panic!("{e}"));
    })
    .await?;
    let repo = cluster.workspace().join("repo");
    std::fs::create_dir_all(&repo)?;
    Ok((cluster, repo))
}

/// Waits until the hub sees the local node's Codex quota in `state`.
async fn quota_state(cluster: &TestCluster, state: &str) -> TestResult {
    let api = cluster.api()?;
    eventually(WAIT, || async {
        let nodes = api.get("/api/v1/nodes").await.ok()?;
        (nodes[0]["quota"][0]["state"] == state).then_some(())
    })
    .await
}

/// How often fake-codex was asked for the account's quota.
fn quota_reads(cluster: &TestCluster) -> usize {
    cluster
        .fake_codex_log()
        .iter()
        .filter(|entry| entry["recv"]["method"] == "account/rateLimits/read")
        .count()
}

/// The node reads the quota before it connects, so the hub gives a node whose account is
/// used up no job, and the job says what it waits for.
#[tokio::test]
async fn a_node_out_of_quota_gets_no_job() -> TestResult {
    let (cluster, repo) = cluster_used_up(false).await?;
    quota_state(&cluster, "exhausted").await?;
    let api = cluster.api()?;
    let job = api.dispatch(TEST_AGENT, "Run.", &repo, json!({})).await?;
    let view = api
        .job_until(job, |j| j["waitingFor"]["reason"] == "quota")
        .await?;
    assert_eq!(view["waitingFor"]["node"], "local", "{view}");
    assert!(view["waitingFor"]["resetsAt"].is_string(), "{view}");
    assert_eq!(view["attempts"], 0);
    cluster.shutdown().await
}

/// An account at 100 % with credits runs jobs. The quota is read again after the job,
/// without a turn, and the hub hears of it at once.
#[tokio::test]
async fn an_account_on_credits_runs_jobs() -> TestResult {
    let (cluster, repo) = cluster_used_up(true).await?;
    quota_state(&cluster, "credits_only").await?;
    assert_eq!(quota_reads(&cluster), 1);
    let api = cluster.api()?;
    let job = api.dispatch(TEST_AGENT, "Run.", &repo, json!({})).await?;
    write_used_up(&cluster.codex_home(), false)?;
    let view = api.finished(job).await?;
    assert_eq!(view["outcome"], "completed", "{view}");
    quota_state(&cluster, "exhausted").await?;
    assert_eq!(quota_reads(&cluster), 2);
    let turns = cluster
        .fake_codex_log()
        .iter()
        .filter(|entry| entry["recv"]["method"] == "turn/start")
        .count();
    assert_eq!(turns, 1);
    cluster.shutdown().await
}

/// `user_plugins` needs both sides: the agent's definition and the node's owner. Then the job
/// runs with plugins on, and the active servers are recorded with its session.
#[tokio::test]
async fn the_users_plugins_need_the_nodes_permission() -> TestResult {
    let desktop = "[agents.desktop]\nruntime = \"codex\"\npermissions = \"full-access\"\n\
                   user_plugins = true\n";
    for allowed in [false, true] {
        let mut config = hub_config()?;
        config
            .agents
            .extend(HubConfig::from_toml_str(desktop)?.agents);
        let cluster = TestCluster::start_with_node(&fake_codex!(), config, |options, _| {
            options.config.policy.max_permissions = Permissions::FullAccess;
            options.config.policy.allow_user_plugins = allowed;
        })
        .await?;
        write_fake_codex_scenario(&cluster.codex_home(), "extra-mcp")?;
        cluster.node_online().await?;
        let api = cluster.api()?;
        let repo = cluster.workspace().join("repo");
        std::fs::create_dir_all(&repo)?;
        if !allowed {
            let body = json!({
                "agent": "desktop",
                "prompt": "Look.",
                "dispatcher": {"kind": "cli"},
                "workspace": {"kind": "directory", "path": repo},
            });
            let (status, body) = api.post("/api/v1/jobs", &body).await?;
            assert_eq!(status, 422, "{body}");
            assert_eq!(body["missing"][0]["requirement"], "user_plugins", "{body}");
            cluster.shutdown().await?;
            continue;
        }
        let job = api.dispatch("desktop", "Look.", &repo, json!({})).await?;
        let view = api.finished(job).await?;
        assert_eq!(view["outcome"], "completed", "{view}");
        let info: String = cluster.hub_db()?.query_row(
            "SELECT body_json FROM node_events WHERE kind = 'session_info' AND job = ?1",
            [i64::try_from(job)?],
            |row| row.get(0),
        )?;
        let servers = serde_json::from_str::<Value>(&info)?["activeMcp"].clone();
        assert_eq!(servers[0]["name"], "github", "{servers}");
        cluster.shutdown().await?;
    }
    Ok(())
}
