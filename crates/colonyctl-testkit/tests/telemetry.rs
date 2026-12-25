//! End to end: a Codex job's OpenTelemetry, sent by `fake-codex` to the attempt's
//! endpoint on the node, reaches the hub without the account or the e-mail address.

use std::time::Duration;

use colonyctl_protocol::node::auth::AccountHmacKey;
use colonyctl_testkit::{
    FAKE_CODEX_ACCOUNT_ID, FAKE_CODEX_EMAIL, FAKE_CODEX_SCENARIO_FILE_NAME, FAKE_CODEX_VERSION,
    TEST_AGENT, TestCluster, TestResult, eventually, fake_codex, write_fake_codex_scenario,
};
use serde_json::json;

/// How long to wait for what arrives after the endpoint closed (10 s after the end).
const AFTER_CLOSE: Duration = Duration::from_secs(60);

/// The thread id `fake-codex` reports, which is its telemetry's `conversation.id`.
const THREAD_ID: &str = "thr_fake";

/// The job's `otel_events` rows: name and attributes, in arrival order.
fn otel_events(cluster: &TestCluster, job: u64) -> Option<Vec<(String, String)>> {
    let db = cluster.hub_db().ok()?;
    let mut select = db
        .prepare(
            "SELECT name, attributes_json FROM otel_events WHERE job = ?1 AND attempt = 1
              ORDER BY id",
        )
        .ok()?;
    let rows = select
        .query_map([job as i64], |row| Ok((row.get(0)?, row.get(1)?)))
        .ok()?
        .collect::<Result<Vec<_>, _>>()
        .ok()?;
    Some(rows)
}

#[tokio::test]
async fn codex_telemetry_reaches_the_hub_without_personal_data() -> TestResult {
    let cluster = TestCluster::start(&fake_codex!()).await?;
    write_fake_codex_scenario(&cluster.codex_home(), "success")?;
    cluster.node_online().await?;
    let api = cluster.api()?;
    let repo = cluster.workspace().join("repo");
    std::fs::create_dir_all(&repo)?;
    let job = api
        .dispatch(TEST_AGENT, "Run the tests.", &repo, json!({}))
        .await?;
    let view = api.finished(job).await?;
    assert_eq!(view["outcome"], "completed", "{view}");

    // fake-codex was pointed at the attempt's endpoint and tagged with the job.
    let log = cluster.fake_codex_log();
    let start = log
        .iter()
        .rev()
        .find(|entry| entry["env"]["COLONYCTL_JOB_ID"].is_string())
        .ok_or("fake-codex logged no job start")?;
    assert_eq!(
        start["env"]["OTEL_RESOURCE_ATTRIBUTES"],
        format!("colonyctl.job_id={job},colonyctl.attempt=1"),
        "{start}"
    );
    let argv = start["argv"].to_string();
    assert!(argv.contains("otel.exporter={otlp-http="), "{argv}");
    assert!(argv.contains(r#"protocol=\"binary\""#), "{argv}");
    let exports: Vec<&serde_json::Value> = log.iter().filter(|e| e["otlp"].is_object()).collect();
    assert!(
        exports
            .iter()
            .any(|e| e["otlp"]["signal"] == "logs" && e["otlp"]["status"] == 200),
        "{exports:?}"
    );

    // The records: a prompt, three responses and, sent on exit, one metric.
    let events = eventually(AFTER_CLOSE, || async {
        otel_events(&cluster, job).filter(|rows| rows.len() >= 5)
    })
    .await
    .map_err(|e| format!("{e}: {:?}", otel_events(&cluster, job)))?;
    let names: Vec<&str> = events.iter().map(|(name, _)| name.as_str()).collect();
    assert_eq!(
        names,
        [
            "codex.user_prompt",
            "codex.sse_event",
            "codex.sse_event",
            "codex.sse_event",
            "fake_codex.turns"
        ]
    );
    for (_, attributes) in &events {
        assert!(!attributes.contains(FAKE_CODEX_EMAIL), "{attributes}");
        assert!(!attributes.contains(FAKE_CODEX_ACCOUNT_ID), "{attributes}");
        assert!(!attributes.contains("user."), "{attributes}");
    }
    assert!(
        events[1]
            .1
            .contains(&format!("\"conversation.id\":\"{THREAD_ID}\""))
    );

    // One usage row per response, ids derived from the conversation and position; Codex
    // telemetry never counts for the job (tests/usage.rs follows the matching to rollout
    // records).
    let usage = eventually(AFTER_CLOSE, || async {
        let db = cluster.hub_db().ok()?;
        let mut select = db
            .prepare(
                "SELECT request_id, role <> 'authoritative', input_uncached, cache_read, output
                   FROM usage_requests WHERE job = ?1 AND source = 'otel' ORDER BY request_id",
            )
            .ok()?;
        let rows = select
            .query_map([job as i64], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, bool>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, i64>(3)?,
                    row.get::<_, i64>(4)?,
                ))
            })
            .ok()?
            .collect::<Result<Vec<_>, _>>()
            .ok()?;
        (rows.len() == 3).then_some(rows)
    })
    .await?;
    let expected = |n: u32, input: i64, cached: i64, output: i64| {
        (format!("{THREAD_ID}:{n}"), true, input, cached, output)
    };
    assert_eq!(
        usage,
        vec![
            expected(1, 2, 0, 0),
            expected(2, 800, 200, 50),
            expected(3, 700, 300, 30)
        ]
    );
    // The responses add up to the protocol totals (2000 in, 500 cached, 80 out).
    assert_eq!(view["tokens"]["output"], 80, "{view}");

    // Once the endpoint closed: the source is complete, and the raw requests are an
    // `otel` artifact without the account or the e-mail address.
    let (records, dropped) = eventually(AFTER_CLOSE, || async {
        cluster
            .hub_db()
            .ok()?
            .query_row(
                "SELECT records, dropped FROM usage_sources
                  WHERE job = ?1 AND attempt = 1 AND source = 'otel'",
                [job as i64],
                |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)),
            )
            .ok()
    })
    .await?;
    assert_eq!((records, dropped), (3, 0));
    let sha256 = eventually(AFTER_CLOSE, || async {
        cluster
            .hub_db()
            .ok()?
            .query_row(
                "SELECT a.sha256 FROM artifacts a JOIN blobs b ON b.sha256 = a.sha256
                  WHERE a.job = ?1 AND a.kind = 'otel'",
                [job as i64],
                |row| row.get::<_, String>(0),
            )
            .ok()
    })
    .await
    .map_err(|e| format!("no otel artifact: {e}"))?;
    let archive = std::fs::read(cluster.data_dir().join("blobs").join(&sha256))?;
    let contains = |needle: &str| {
        archive
            .windows(needle.len())
            .any(|window| window == needle.as_bytes())
    };
    assert!(!contains(FAKE_CODEX_EMAIL) && !contains(FAKE_CODEX_ACCOUNT_ID));
    assert!(contains(THREAD_ID) && contains("codex.sse_event"));
    let header_len = u32::from_be_bytes(archive[..4].try_into()?) as usize;
    let header: serde_json::Value = serde_json::from_slice(&archive[4..4 + header_len])?;
    assert_eq!(header["signal"], "logs");
    assert_eq!(header["contentType"], "application/x-protobuf");

    // Nothing else the job uploaded names the e-mail address: Codex's raw output has its
    // answer to `account/read`, where it is masked.
    let uploaded: Vec<(String, String)> = {
        let db = cluster.hub_db()?;
        let mut rows = db.prepare(
            "SELECT a.kind, a.sha256 FROM artifacts a JOIN blobs b ON b.sha256 = a.sha256
              WHERE a.job = ?1",
        )?;
        rows.query_map([job as i64], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<Result<_, _>>()?
    };
    let mut account_answers = 0;
    for (kind, sha256) in &uploaded {
        let bytes = std::fs::read(cluster.data_dir().join("blobs").join(sha256))?;
        let text = String::from_utf8_lossy(&bytes);
        assert!(!text.contains(FAKE_CODEX_EMAIL), "{kind} names the address");
        account_answers += text.matches("requiresOpenaiAuth").count();
    }
    assert_eq!(account_answers, 1, "{uploaded:?}");

    // The account is known to the hub only as its HMAC.
    let key: AccountHmacKey =
        std::fs::read_to_string(cluster.data_dir().join("secrets").join("account-hmac-key"))?
            .trim()
            .parse()?;
    let account_hmac: Option<String> = cluster.hub_db()?.query_row(
        "SELECT account_hmac FROM sessions WHERE job = ?1 AND attempt = 1",
        [job as i64],
        |row| row.get(0),
    )?;
    assert_eq!(account_hmac, Some(key.account_hmac(FAKE_CODEX_ACCOUNT_ID)?));

    cluster.shutdown().await
}

/// A value in the user's Codex configuration that must not leave the node.
const CONFIG_SECRET: &str = "tok-docs-5150";

/// A Codex job's attempt records its environment fingerprint (without the test machine's
/// paths or the configuration's secrets), its session's CLI version, model and billing
/// mode, the quota fake-codex reports, and, once the account is known from telemetry,
/// how many other jobs used the account meanwhile. The next job starts with that quota.
#[tokio::test]
async fn a_codex_job_records_its_environment_session_and_quota() -> TestResult {
    let cluster = TestCluster::start(&fake_codex!()).await?;
    // The quota read after the job differs from what the job itself reports (43 %).
    std::fs::write(
        cluster.codex_home().join(FAKE_CODEX_SCENARIO_FILE_NAME),
        json!({
            "scenario": "success",
            "rateLimits": { "primary": { "usedPercent": 44, "windowDurationMins": 300 } }
        })
        .to_string(),
    )?;
    std::fs::write(
        cluster.codex_home().join("config.toml"),
        format!(
            "[mcp_servers.docs]\ncommand = \"docs-mcp\"\nenv = {{ DOCS_TOKEN = \"{CONFIG_SECRET}\" }}\n"
        ),
    )?;
    cluster.node_online().await?;
    let api = cluster.api()?;
    let repo = cluster.workspace().join("repo");
    std::fs::create_dir_all(&repo)?;
    let git = std::process::Command::new("git")
        .arg("-C")
        .arg(&repo)
        .args(["init", "-q"])
        .status()
        .is_ok_and(|status| status.success());
    let job = api
        .dispatch(TEST_AGENT, "Run the tests.", &repo, json!({}))
        .await?;
    let view = api.finished(job).await?;
    assert_eq!(view["outcome"], "completed", "{view}");

    let (fingerprint, parts, quota_end): (String, String, String) = cluster.hub_db()?.query_row(
        "SELECT env_fingerprint, env_fingerprint_json, quota_end_json FROM attempts
          WHERE job = ?1 AND attempt = 1",
        [job as i64],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )?;
    assert_eq!(fingerprint.len(), 64);
    let json: serde_json::Value = serde_json::from_str(&parts)?;
    assert_eq!(
        colonyctl_protocol::node::SessionInfoEvent::fingerprint_of(
            json.as_object().ok_or("not an object")?
        )
        .to_hex(),
        fingerprint
    );
    assert_eq!(json["runtime"], "codex");
    assert_eq!(json["cli"]["version"], FAKE_CODEX_VERSION);
    let labels: Vec<&str> = json["inputs"]
        .as_array()
        .ok_or("no inputs")?
        .iter()
        .filter_map(|input| input["label"].as_str())
        .collect();
    assert_eq!(
        labels,
        [
            "codex-home/config.toml",
            "codex-home/AGENTS.md",
            "codex-home/skills"
        ]
    );
    assert!(json["inputs"][0]["sha256"].is_string(), "{json}");
    let servers: Vec<&str> = json["report"]["mcpServers"]
        .as_array()
        .ok_or("no report")?
        .iter()
        .filter_map(|server| server["name"].as_str())
        .collect();
    assert_eq!(servers, ["docs"], "{json}");
    assert!(
        json["report"]["effectiveConfigSha256"].is_string(),
        "{json}"
    );
    if git {
        // A new repository: no commit yet, nothing changed.
        assert_eq!(json["git"]["changed"], 0, "{json}");
        assert_eq!(json["git"]["untracked"], 0, "{json}");
        assert!(json["git"].get("commit").is_none(), "{json}");
    }
    // Nothing of the test machine's paths, nor the configuration's secret.
    let root = cluster.codex_home();
    let root = root.parent().ok_or("no cluster directory")?;
    let mut private = vec![
        root.to_string_lossy().into_owned(),
        CONFIG_SECRET.to_owned(),
    ];
    if let Some(home) = std::env::home_dir() {
        private.push(home.to_string_lossy().into_owned());
    }
    for path in private {
        assert!(!parts.contains(&path), "{path} in {parts}");
        assert!(
            !parts.contains(&path.replace('\\', "\\\\")),
            "{path} in {parts}"
        );
        assert!(
            !parts.contains(&path.replace('\\', "/")),
            "{path} in {parts}"
        );
    }

    let (cli, model, billing): (String, String, String) = cluster.hub_db()?.query_row(
        "SELECT cli_version, model, billing_mode FROM sessions WHERE job = ?1 AND attempt = 1",
        [job as i64],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )?;
    assert_eq!(
        (cli.as_str(), model.as_str(), billing.as_str()),
        (FAKE_CODEX_VERSION, "gpt-fake", "subscription")
    );

    let quota_end: serde_json::Value = serde_json::from_str(&quota_end)?;
    let primary = quota_end
        .as_array()
        .ok_or("quota is no array")?
        .iter()
        .find(|window| window["limitId"] == "primary")
        .ok_or("no primary window")?;
    assert_eq!(primary["usedPercent"], 43.0, "{quota_end}");

    // The account arrives with the telemetry; no other job used it meanwhile.
    let concurrent = eventually(AFTER_CLOSE, || async {
        cluster
            .hub_db()
            .ok()?
            .query_row(
                "SELECT concurrent_jobs FROM attempts WHERE job = ?1 AND attempt = 1",
                [job as i64],
                |row| row.get::<_, Option<i64>>(0),
            )
            .ok()
            .flatten()
    })
    .await?;
    assert_eq!(concurrent, 0);

    // After the job the node read the quota again; the next job starts with that.
    eventually(AFTER_CLOSE, || async {
        let nodes = api.get("/api/v1/nodes").await.ok()?;
        let windows = nodes[0]["rateLimits"].as_array()?;
        windows
            .iter()
            .any(|w| w["limitId"] == "primary" && w["usedPercent"] == 44.0)
            .then_some(())
    })
    .await?;
    let next = api
        .dispatch(TEST_AGENT, "Run the tests again.", &repo, json!({}))
        .await?;
    api.finished(next).await?;
    let quota_start: String = cluster.hub_db()?.query_row(
        "SELECT quota_start_json FROM attempts WHERE job = ?1 AND attempt = 1",
        [next as i64],
        |row| row.get(0),
    )?;
    assert!(quota_start.contains("\"usedPercent\":44"), "{quota_start}");
    cluster.shutdown().await
}
