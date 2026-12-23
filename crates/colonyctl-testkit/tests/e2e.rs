//! End-to-end tests: a hub and a node in this process, the Codex runtime running
//! `fake-codex`. No network, no Codex installation, no login.

use std::process::Command;
use std::time::Duration;

use colonyctl_protocol::config::HubConfig;
use colonyctl_protocol::domain::Permissions;
use colonyctl_testkit::{
    FAKE_CODEX_VERSION, JUDGE_AGENT, TEST_AGENT, TestCluster, TestResult, codex_registry,
    eventually, fake_codex, fake_codex_options, hub_config, node_config, process_alive,
    write_fake_codex_scenario,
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

/// A job dispatched through the HTTP API runs to the end on the node with fake-codex:
/// steps of every kind, the final message, token use, a structured verdict, and the raw
/// archive uploaded as a blob.
#[tokio::test]
async fn a_job_runs_to_completion_with_steps_usage_verdict_and_raw_archive() -> TestResult {
    let cluster = TestCluster::start(&fake_codex!()).await?;
    write_fake_codex_scenario(&cluster.codex_home(), "success")?;
    cluster.node_online().await?;
    let api = cluster.api()?;
    let repo = cluster.workspace().join("repo");
    std::fs::create_dir_all(&repo)?;

    let job = api
        .dispatch(
            JUDGE_AGENT,
            "Run the tests.",
            &repo,
            json!({"title": "full job"}),
        )
        .await?;
    let view = api.finished(job).await?;
    assert_eq!(view["outcome"], "completed", "{view}");
    assert_eq!(view["verdict"], "passed", "{view}");
    assert_eq!(view["untrusted"]["verdictSummary"], "all good", "{view}");
    assert_eq!(view["node"], "local");
    assert_eq!(view["attempts"], 1);
    let final_message = view["untrusted"]["finalMessage"]
        .as_str()
        .unwrap_or_default();
    assert!(final_message.contains("all good"), "{view}");
    // Cumulative totals of the last report (fake-codex reports 2000 in, 500 cached, 80 out).
    let tokens = &view["tokens"];
    assert!(tokens.is_object(), "{view}");
    assert_eq!(tokens["output"], 80, "{view}");

    // Codex runs in, and the hub records, the plain form of the working directory: on
    // Windows `cmd.exe` refuses a `\\?\` one.
    let cwd = cluster
        .fake_codex_log()
        .iter()
        .rev()
        .find(|entry| entry["env"]["COLONYCTL_JOB_ID"].is_string())
        .and_then(|entry| entry["cwd"].as_str().map(str::to_owned))
        .ok_or("fake-codex logged no working directory")?;
    assert!(!cwd.starts_with(r"\\?\"), "{cwd}");
    assert!(std::path::Path::new(&cwd).ends_with("repo"), "{cwd}");
    let recorded: String = cluster.hub_db()?.query_row(
        "SELECT working_directory FROM attempts WHERE job = ?1",
        [job as i64],
        |row| row.get(0),
    )?;
    assert_eq!(recorded, cwd);

    let steps = api.steps(job).await?;
    let kinds: Vec<&str> = steps
        .iter()
        .filter_map(|s| s["untrusted"]["kind"].as_str())
        .collect();
    for kind in [
        "thinking",
        "tool_call",
        "tool_result",
        "file_change",
        "message",
    ] {
        assert!(kinds.contains(&kind), "no {kind} step in {kinds:?}");
    }
    let seqs: Vec<u64> = steps.iter().filter_map(|s| s["seq"].as_u64()).collect();
    let expected: Vec<u64> = (1..=seqs.len() as u64).collect();
    assert_eq!(seqs, expected, "steps are numbered from 1 without gaps");

    // The raw archive arrives as a `raw_output` artifact whose blob the hub holds.
    let (sha256, size) = eventually(Duration::from_secs(30), || async {
        let db = cluster.hub_db().ok()?;
        db.query_row(
            "SELECT a.sha256, b.size FROM artifacts a JOIN blobs b ON b.sha256 = a.sha256
              WHERE a.job = ?1 AND a.kind = 'raw_output'",
            [job as i64],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?)),
        )
        .ok()
    })
    .await
    .map_err(|e| format!("no raw_output artifact: {e}"))?;
    let archive = std::fs::read_to_string(cluster.data_dir().join("blobs").join(&sha256))?;
    assert_eq!(archive.len() as i64, size);
    let header: serde_json::Value =
        serde_json::from_str(archive.lines().next().unwrap_or_default())?;
    assert_eq!(header["format"], "colonyctl-raw/1", "{header}");
    assert!(archive.contains("turn/completed"));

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
    // Counted from the stop, before waiting for the job to finish.
    eventually(
        Duration::from_secs(10).saturating_sub(stopped_at.elapsed()),
        || async { (!process_alive(agent) && !process_alive(grandchild)).then_some(()) },
    )
    .await
    .map_err(|e| {
        format!(
            "fake-codex {agent} or its grandchild {grandchild} still runs {:?} after the stop: {e}",
            stopped_at.elapsed()
        )
    })?;
    let view = api.finished(job).await?;
    assert_eq!(view["outcome"], "stopped", "{view}");
    assert_eq!(view["stop"]["reason"], "test", "{view}");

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

/// M1a nodes do not support skills (M1b): a job of an agent with skills is refused
/// explicitly and, with no other node, ends as `infra_error` naming the reason.
#[tokio::test]
async fn a_job_with_skills_is_refused_until_m1b() -> TestResult {
    let mut config = hub_config()?;
    let text = "[agents.skilled]\nruntime = \"codex\"\npermissions = \"workspace-write\"\nskills = [\"api-kit\"]\n";
    let skilled = colonyctl_protocol::config::HubConfig::from_toml_str(text)?;
    config.agents.extend(skilled.agents);
    let cluster = TestCluster::start_prepared(&fake_codex!(), config, |home| {
        let skill = home.join("skills").join("api-kit");
        std::fs::create_dir_all(&skill)?;
        std::fs::write(skill.join("SKILL.md"), "# API kit\n")?;
        Ok(())
    })
    .await?;
    cluster.node_online().await?;
    let api = cluster.api()?;
    let repo = cluster.workspace().join("repo");
    std::fs::create_dir_all(&repo)?;
    let job = api
        .dispatch("skilled", "Use the kit.", &repo, json!({}))
        .await?;
    let view = api.finished(job).await?;
    assert_eq!(view["outcome"], "infra_error", "{view}");
    assert_eq!(
        view["lastRejection"]["reason"], "unsupported_option",
        "{view}"
    );
    let error = view["untrusted"]["error"].as_str().unwrap_or_default();
    assert!(error.starts_with("unsupported_option: skills"), "{error}");
    assert!(
        error.contains("M1b") && error.contains("api-kit"),
        "{error}"
    );
    let runs = cluster
        .fake_codex_log()
        .into_iter()
        .filter(|entry| entry["env"]["COLONYCTL_JOB_ID"].is_string())
        .count();
    assert_eq!(runs, 0, "nothing ran");
    cluster.shutdown().await
}

/// How many jobs fake-codex ran (its log entries that carry a job id).
fn job_runs(cluster: &TestCluster) -> usize {
    cluster
        .fake_codex_log()
        .into_iter()
        .filter(|entry| entry["env"]["COLONYCTL_JOB_ID"].is_string())
        .count()
}

/// A node in Windows session 0 (acted out: its Codex runtime is told so), where Codex's
/// sandboxed commands time out, refuses `read-only` and `workspace-write` jobs with
/// `runtime_unavailable` and says why; with no other node they end as `infra_error`
/// without running. A `full-access` job runs without the sandbox and completes (this
/// node's `max_permissions` allows it; the `node.toml` of `colonyctl init` does not). The
/// warning of the node's Codex runtime reaches the hub in `node_info`.
#[tokio::test]
async fn a_node_in_session_0_refuses_jobs_that_need_codexs_sandbox() -> TestResult {
    let mut config = hub_config()?;
    let text = "[agents.reader]\nruntime = \"codex\"\npermissions = \"read-only\"\n\n\
                [agents.unboxed]\nruntime = \"codex\"\npermissions = \"full-access\"\n";
    config.agents.extend(HubConfig::from_toml_str(text)?.agents);
    let fake_codex = fake_codex!();
    let cluster = TestCluster::start_with_node(&fake_codex, config, |options, codex_home| {
        options.config.policy.max_permissions = Permissions::FullAccess;
        options.runtimes = codex_registry(
            fake_codex_options(&fake_codex, codex_home).with_interactive_session(false),
        );
    })
    .await?;
    write_fake_codex_scenario(&cluster.codex_home(), "success")?;
    cluster.node_online().await?;
    let api = cluster.api()?;
    let repo = cluster.workspace().join("repo");
    std::fs::create_dir_all(&repo)?;

    for agent in ["reader", TEST_AGENT] {
        let job = api
            .dispatch(agent, "Look around.", &repo, json!({}))
            .await?;
        let view = api.finished(job).await?;
        assert_eq!(view["outcome"], "infra_error", "{view}");
        assert_eq!(
            view["lastRejection"]["reason"], "runtime_unavailable",
            "{view}"
        );
        let error = view["untrusted"]["error"].as_str().unwrap_or_default();
        assert!(error.starts_with("runtime_unavailable: "), "{error}");
        assert!(
            error.contains("session 0") && error.contains("desktop session"),
            "{error}"
        );
    }
    assert_eq!(job_runs(&cluster), 0, "no sandboxed job ran");

    let job = api
        .dispatch("unboxed", "Look around.", &repo, json!({}))
        .await?;
    let view = api.finished(job).await?;
    assert_eq!(view["outcome"], "completed", "{view}");
    assert_eq!(job_runs(&cluster), 1);

    let info: String = cluster.hub_db()?.query_row(
        "SELECT info_json FROM nodes WHERE name = 'local'",
        [],
        |row| row.get(0),
    )?;
    assert!(info.contains("session 0"), "{info}");
    cluster.shutdown().await
}
