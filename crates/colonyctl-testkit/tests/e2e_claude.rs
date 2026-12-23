//! End-to-end tests of Claude Code jobs: a hub and a node in this process, the node's
//! Claude Code runtime running `fake-claude`. No real `claude` CLI (ADR 0018), no network,
//! no login.

use std::time::Duration;

use colonyctl_platform::ProcessIdentity;
use colonyctl_protocol::node::auth::AccountHmacKey;
use colonyctl_testkit::{
    CLAUDE_AGENT, FAKE_CLAUDE_ACCOUNT_UUID, FAKE_CLAUDE_EMAIL, FAKE_CLAUDE_VERSION, TestCluster,
    TestResult, claude_hub_config, eventually, fake_claude, fake_codex, grandchild_process,
    logged_process, write_fake_claude_scenario,
};
use serde_json::{Value, json};

/// How long to wait for what arrives after the telemetry endpoint closed (10 s after the
/// end).
const AFTER_CLOSE: Duration = Duration::from_secs(60);

/// The job's first attempt's `usage_reconciled` and `usage_mismatch_json`.
fn reconciliation(cluster: &TestCluster, job: u64) -> Option<(Option<i64>, Option<Value>)> {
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

/// The `records` the node reported for the job's telemetry source, once it did.
fn otel_source_records(cluster: &TestCluster, job: u64) -> Option<i64> {
    cluster
        .hub_db()
        .ok()?
        .query_row(
            "SELECT records FROM usage_sources WHERE job = ?1 AND attempt = 1 AND source = 'otel'",
            [job as i64],
            |r| r.get(0),
        )
        .ok()
}

/// Dispatches a job of `agent` with fake-claude's `scenario` and waits until it finished
/// as `completed`.
async fn run(cluster: &TestCluster, agent: &str, scenario: &str) -> TestResult<u64> {
    write_fake_claude_scenario(&cluster.claude_config_dir(), scenario)?;
    cluster.node_online().await?;
    let api = cluster.api()?;
    let repo = cluster.workspace().join("repo");
    std::fs::create_dir_all(&repo)?;
    let job = api.dispatch(agent, "Check it.", &repo, json!({})).await?;
    let view = api.finished(job).await?;
    assert_eq!(view["outcome"], "completed", "{view}");
    Ok(job)
}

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

    // The transcript and the subagent's are uploaded as transcripts.
    let transcripts = eventually(Duration::from_secs(30), || async {
        let db = cluster.hub_db().ok()?;
        let mut select = db
            .prepare(
                "SELECT a.name FROM artifacts a JOIN blobs b ON b.sha256 = a.sha256
                  WHERE a.job = ?1 AND a.kind = 'transcript' ORDER BY a.name",
            )
            .ok()?;
        let names = select
            .query_map([job as i64], |row| row.get::<_, String>(0))
            .ok()?
            .collect::<Result<Vec<_>, _>>()
            .ok()?;
        (names.len() == 2).then_some(names)
    })
    .await
    .map_err(|e| format!("no transcripts: {e}"))?;
    let mut expected = vec![format!("{session}.jsonl"), "agent-1.jsonl".to_owned()];
    expected.sort();
    assert_eq!(transcripts, expected);
    cluster.shutdown().await
}

/// A Claude Code job's telemetry is its usage of record: the `api_request` events become
/// authoritative `otel` rows keyed by their request ids, which add up to the result's
/// `modelUsage` (`usage_reconciled = 1`); the session records the account as its HMAC,
/// the billing mode and the CLI version, and the attempt its environment fingerprint,
/// without the test machine's paths or the account's e-mail address.
#[tokio::test]
async fn a_claude_job_reconciles_its_telemetry_and_records_its_session() -> TestResult {
    let cluster = TestCluster::start_with_claude(&fake_codex!(), &fake_claude!()).await?;
    let job = run(&cluster, CLAUDE_AGENT, "success").await?;
    let (reconciled, details) = eventually(AFTER_CLOSE, || async {
        reconciliation(&cluster, job).filter(|(r, _)| r.is_some())
    })
    .await
    .map_err(|e| format!("{e}: {:?}", reconciliation(&cluster, job)))?;
    assert_eq!(reconciled, Some(1), "{details:?}");
    let details = details.ok_or("no details")?;
    assert_eq!(
        details["sources"]["otel"],
        json!({"records": 2, "rows": 2, "dropped": 0})
    );
    assert_eq!(details["auxiliaryRows"], 0);

    type Row = (String, String, i64, i64, i64, i64, Option<String>);
    let rows: Vec<Row> = {
        let db = cluster.hub_db()?;
        let mut select = db.prepare(
            "SELECT request_id, role, input_uncached, cache_read, cache_write, output, model_served
               FROM usage_requests WHERE job = ?1 AND source = 'otel' ORDER BY request_id",
        )?;
        select
            .query_map([job as i64], |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                    r.get(6)?,
                ))
            })?
            .collect::<Result<_, _>>()?
    };
    let model = Some("claude-fake-5".to_owned());
    assert_eq!(
        rows,
        vec![
            (
                "req_fake_1".into(),
                "authoritative".into(),
                1200,
                5000,
                800,
                300,
                model.clone()
            ),
            (
                "req_fake_2".into(),
                "authoritative".into(),
                300,
                6000,
                0,
                120,
                model
            ),
        ]
    );
    let view = cluster.api()?.job(job).await?;
    assert_eq!(
        view["usage"],
        json!({"source": "per_request", "reconciled": true})
    );
    assert_eq!(view["tokens"]["inputUncached"], 1500, "{view}");
    assert_eq!(view["tokens"]["cacheRead"], 11_000, "{view}");

    // The account only as its HMAC; the billing mode from detection.
    let key: AccountHmacKey =
        std::fs::read_to_string(cluster.data_dir().join("secrets").join("account-hmac-key"))?
            .trim()
            .parse()?;
    let account = eventually(AFTER_CLOSE, || async {
        cluster
            .hub_db()
            .ok()?
            .query_row(
                "SELECT account_hmac FROM sessions WHERE job = ?1 AND attempt = 1",
                [job as i64],
                |row| row.get::<_, Option<String>>(0),
            )
            .ok()
            .flatten()
    })
    .await?;
    assert_eq!(account, key.account_hmac(FAKE_CLAUDE_ACCOUNT_UUID)?);
    let (cli, model, billing): (String, String, String) = cluster.hub_db()?.query_row(
        "SELECT cli_version, model, billing_mode FROM sessions WHERE job = ?1 AND attempt = 1",
        [job as i64],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )?;
    let api_key_in_env = ["ANTHROPIC_API_KEY", "ANTHROPIC_AUTH_TOKEN"]
        .iter()
        .any(|name| std::env::var_os(name).is_some_and(|v| !v.is_empty()));
    let expected_billing = if api_key_in_env {
        "api"
    } else {
        "subscription"
    };
    assert_eq!(
        (cli.as_str(), model.as_str(), billing.as_str()),
        (FAKE_CLAUDE_VERSION, "claude-fake-5", expected_billing)
    );
    let telemetry: Vec<String> = {
        let db = cluster.hub_db()?;
        let mut select =
            db.prepare("SELECT attributes_json FROM otel_events WHERE job = ?1 ORDER BY id")?;
        select
            .query_map([job as i64], |row| row.get(0))?
            .collect::<Result<_, _>>()?
    };
    assert_eq!(telemetry.len(), 2);
    for attributes in &telemetry {
        for private in [
            FAKE_CLAUDE_EMAIL,
            FAKE_CLAUDE_ACCOUNT_UUID,
            "user.",
            "organization.",
        ] {
            assert!(!attributes.contains(private), "{private} in {attributes}");
        }
    }

    // The environment fingerprint: the configuration's labels and the agent's report.
    let (fingerprint, parts): (String, String) = cluster.hub_db()?.query_row(
        "SELECT env_fingerprint, env_fingerprint_json FROM attempts WHERE job = ?1 AND attempt = 1",
        [job as i64],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    assert_eq!(fingerprint.len(), 64);
    let json: Value = serde_json::from_str(&parts)?;
    assert_eq!(json["runtime"], "claude-code");
    assert_eq!(json["cli"]["version"], FAKE_CLAUDE_VERSION);
    let labels: Vec<&str> = json["inputs"]
        .as_array()
        .ok_or("no inputs")?
        .iter()
        .filter_map(|input| input["label"].as_str())
        .collect();
    assert!(
        labels.contains(&"claude-config/settings.json")
            && labels.contains(&"managed/managed-settings.json")
            && labels.contains(&"workspace/.claude/settings.json"),
        "{labels:?}"
    );
    assert_eq!(json["report"]["permissionMode"], "acceptEdits", "{json}");
    assert_eq!(json["report"]["mcpServers"], json!([]), "{json}");
    let root = cluster.claude_config_dir();
    let root = root.parent().ok_or("no cluster directory")?;
    let mut private = vec![root.to_string_lossy().into_owned()];
    if let Some(home) = std::env::home_dir() {
        private.push(home.to_string_lossy().into_owned());
    }
    for path in private {
        for form in [
            path.clone(),
            path.replace('\\', "\\\\"),
            path.replace('\\', "/"),
        ] {
            assert!(!parts.contains(&form), "{form} in {parts}");
        }
    }
    cluster.shutdown().await
}

/// Telemetry that does not add up to `modelUsage` is a mismatch (`usage_reconciled = 0`);
/// without telemetry a job has only its totals and stays unreconciled.
#[tokio::test]
async fn mismatched_and_missing_claude_telemetry() -> TestResult {
    let cluster = TestCluster::start_with_claude(&fake_codex!(), &fake_claude!()).await?;
    let job = run(&cluster, CLAUDE_AGENT, "otel-mismatch").await?;
    let (reconciled, details) = eventually(AFTER_CLOSE, || async {
        reconciliation(&cluster, job).filter(|(r, _)| r.is_some())
    })
    .await?;
    assert_eq!(reconciled, Some(0), "{details:?}");
    let details = details.ok_or("no details")?;
    assert_eq!(
        details["classes"]["inputUncached"],
        json!({"authoritative": 1507, "totals": 1500, "difference": 7})
    );
    assert_eq!(details["classes"]["output"]["difference"], 0);
    let view = cluster.api()?.job(job).await?;
    assert_eq!(
        view["usage"],
        json!({"source": "per_request", "reconciled": false})
    );

    let job = run(&cluster, CLAUDE_AGENT, "otel-missing").await?;
    // Once the endpoint closed the source is complete, without a record.
    let records = eventually(AFTER_CLOSE, || async { otel_source_records(&cluster, job) }).await?;
    assert_eq!(records, 0);
    let (reconciled, _) = reconciliation(&cluster, job).ok_or("no attempt")?;
    assert_eq!(reconciled, None);
    let view = cluster.api()?.job(job).await?;
    assert_eq!(
        view["usage"],
        json!({"source": "totals_only", "reconciled": null})
    );
    assert_eq!(view["tokens"]["inputUncached"], 1500, "{view}");
    cluster.shutdown().await
}

/// A job of a Claude Code agent with skills runs with the skills as a plugin: the node
/// unpacks the bundle, the runtime copies the skill into the job's plugin directory and
/// passes it with `--plugin-dir`.
#[tokio::test]
async fn a_claude_job_with_skills_loads_them_as_a_plugin() -> TestResult {
    let mut config = claude_hub_config()?;
    let text = "[agents.claude-skilled]\nruntime = \"claude-code\"\npermissions = \"workspace-write\"\nskills = [\"api-kit\"]\n";
    config
        .agents
        .extend(colonyctl_protocol::config::HubConfig::from_toml_str(text)?.agents);
    let cluster =
        TestCluster::start_with_claude_prepared(&fake_codex!(), &fake_claude!(), config, |home| {
            let skill = home.join("skills").join("api-kit");
            std::fs::create_dir_all(&skill)?;
            std::fs::write(skill.join("SKILL.md"), "# API kit\n")?;
            Ok(())
        })
        .await?;
    let job = run(&cluster, "claude-skilled", "success").await?;
    let entries = job_entries(&cluster);
    let argv = entries
        .last()
        .and_then(|entry| entry["argv"].as_array())
        .cloned()
        .ok_or("fake-claude logged no job")?;
    let position = argv
        .iter()
        .position(|a| a == "--plugin-dir")
        .ok_or("no --plugin-dir")?;
    let plugin = std::path::PathBuf::from(argv[position + 1].as_str().ok_or("no plugin dir")?);
    assert_eq!(
        std::fs::read_to_string(plugin.join("skills").join("api-kit").join("SKILL.md"))?,
        "# API kit\n"
    );
    let manifest: Value = serde_json::from_str(&std::fs::read_to_string(
        plugin.join(".claude-plugin").join("plugin.json"),
    )?)?;
    assert_eq!(manifest["name"], "colonyctl-job");
    // Claude Code reported the skill by its plugin name.
    let skills: String = cluster.hub_db()?.query_row(
        "SELECT json_extract(env_fingerprint_json, '$.report.skills') FROM attempts WHERE job = ?1",
        [job as i64],
        |row| row.get(0),
    )?;
    assert_eq!(skills, r#"["colonyctl-job:api-kit"]"#);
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
