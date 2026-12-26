//! `qarig mcp` against a real hub with its node running `fake-codex` (M1a
//! acceptance: an orchestrator dispatches through MCP and gets the result).

use std::path::{Path, PathBuf};

use qarig_protocol::api::mcp::{MAX_STEP_TEXT_BYTES, tools};
use qarig_testkit::{TEST_AGENT, TestCluster, TestResult, workspace_binary};
use rmcp::ServiceExt;
use rmcp::model::{
    CallToolRequestParams, CallToolResult, ContentBlock, MetaObject, RequestMetaObject,
};
use rmcp::service::{RoleClient, RunningService};
use rmcp::transport::{ConfigureCommandExt, TokioChildProcess};
use serde_json::{Map, Value, json};

type Client = RunningService<RoleClient, ()>;

fn qarig() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_qarig"))
}

async fn connect(home: &Path, env: &[(&str, &str)]) -> TestResult<Client> {
    let command = tokio::process::Command::new(qarig()).configure(|cmd| {
        cmd.arg("mcp")
            .env("QARIG_HOME", home)
            .env_remove("CLAUDE_CODE_SESSION_ID")
            .env_remove("QARIG_JOB_ID")
            .env_remove("RUST_LOG");
        for (name, value) in env {
            cmd.env(name, value);
        }
    });
    Ok(().serve(TokioChildProcess::new(command)?).await?)
}

fn object(value: Value) -> TestResult<Map<String, Value>> {
    match value {
        Value::Object(map) => Ok(map),
        other => Err(format!("not an object: {other}").into()),
    }
}

/// Calls a tool and returns its result as JSON and whether it is an error.
async fn call(
    client: &Client,
    name: &'static str,
    arguments: Value,
    meta: Option<Value>,
) -> TestResult<(Value, bool)> {
    let mut params = CallToolRequestParams::new(name).with_arguments(object(arguments)?);
    if let Some(meta) = meta {
        params.meta = Some(RequestMetaObject(MetaObject(object(meta)?)));
    }
    let result: CallToolResult = client.call_tool(params).await?;
    let text = match result.content.as_slice() {
        [ContentBlock::Text(text)] => text.text.clone(),
        other => return Err(format!("expected one text block: {other:?}").into()),
    };
    Ok((serde_json::from_str(&text)?, result.is_error == Some(true)))
}

#[tokio::test]
async fn an_orchestrator_dispatches_waits_and_reads_steps_through_mcp() -> TestResult {
    let fake_codex = workspace_binary(&qarig(), "fake-codex")?;
    let cluster = TestCluster::start(&fake_codex).await?;
    qarig_testkit::write_fake_codex_scenario(&cluster.codex_home(), "long-message")?;
    cluster.write_client_config()?;
    cluster.node_online().await?;
    let repo = cluster.workspace().join("repo");
    std::fs::create_dir_all(&repo)?;
    let home = cluster.data_dir();
    let client = connect(&home, &[]).await?;

    // A Codex orchestrator's tool call carries its thread and turn in `_meta`.
    let meta = json!({"x-codex-turn-metadata": {"thread_id": "thr-orch", "turn_id": "turn-7"}});
    let (dispatched, is_error) = call(
        &client,
        tools::DISPATCH_JOB,
        json!({
            "agent": TEST_AGENT,
            "prompt": "Write a long report.",
            "workspace": {"kind": "directory", "path": repo},
        }),
        Some(meta),
    )
    .await?;
    assert!(!is_error, "{dispatched}");
    assert_eq!(dispatched["task"], "codex:thr-orch", "{dispatched}");
    let job = dispatched["job"].as_u64().ok_or("no job id")?;

    let (waited, is_error) = call(
        &client,
        tools::WAIT_JOBS,
        json!({"jobs": [job], "mode": "all", "timeout_s": 60}),
        None,
    )
    .await?;
    assert!(!is_error, "{waited}");
    assert_eq!(waited["timedOut"], false, "{waited}");
    assert_eq!(waited["pending"], json!([]), "{waited}");
    let finished = &waited["finished"][0];
    assert_eq!(finished["id"], job);
    assert_eq!(finished["outcome"], "completed", "{finished}");
    assert_eq!(finished["task"], "codex:thr-orch");

    // The task is the orchestrator's thread, and the hub recorded who dispatched.
    let api = cluster.api()?;
    let task = api.get("/api/v1/tasks/codex:thr-orch").await?;
    assert_eq!(task["dispatcher"]["kind"], "codex", "{task}");
    assert_eq!(task["dispatcher"]["sessionId"], "thr-orch", "{task}");

    // Agent text longer than 4 KiB is cut in tool results and the step marked truncated;
    // the API still has all of it.
    let (steps, is_error) = call(
        &client,
        tools::GET_JOB_STEPS,
        json!({"job": job, "kinds": ["message"]}),
        None,
    )
    .await?;
    assert!(!is_error, "{steps}");
    let messages = steps["steps"].as_array().ok_or("no steps")?;
    let long = messages
        .iter()
        .find(|s| s["truncated"] == true)
        .ok_or_else(|| format!("no truncated message step in {steps}"))?;
    let text = long["untrusted"]["markdown"].as_str().unwrap_or_default();
    assert_eq!(text.len(), MAX_STEP_TEXT_BYTES);
    let full = api.steps(job).await?;
    assert!(
        full.iter().any(|s| s["untrusted"]["markdown"]
            .as_str()
            .is_some_and(|t| t.len() == 10_000)),
        "the API returns the whole message"
    );
    let _ = client.cancel().await;

    // Inside a job (QARIG_JOB_ID set by the node), dispatch is refused locally.
    let inside = connect(&home, &[("QARIG_JOB_ID", &job.to_string())]).await?;
    let (refused, is_error) = call(
        &inside,
        tools::DISPATCH_JOB,
        json!({
            "agent": TEST_AGENT,
            "prompt": "Recursion.",
            "workspace": {"kind": "directory", "path": repo},
        }),
        None,
    )
    .await?;
    assert!(is_error);
    assert_eq!(refused["code"], "dispatch_inside_job", "{refused}");
    let _ = inside.cancel().await;
    let jobs = api.get("/api/v1/jobs").await?;
    assert_eq!(jobs["jobs"].as_array().map(Vec::len), Some(1), "{jobs}");

    cluster.shutdown().await
}

#[tokio::test]
async fn the_claude_code_session_that_started_the_server_is_the_task() -> TestResult {
    let fake_codex = workspace_binary(&qarig(), "fake-codex")?;
    let cluster = TestCluster::start(&fake_codex).await?;
    cluster.write_client_config()?;
    cluster.node_online().await?;
    let repo = cluster.workspace().join("repo");
    std::fs::create_dir_all(&repo)?;
    // Claude Code sets CLAUDE_CODE_SESSION_ID in the stdio MCP servers it starts; its
    // tool calls carry no Codex metadata.
    let client = connect(
        &cluster.data_dir(),
        &[("CLAUDE_CODE_SESSION_ID", "8f2c-claude")],
    )
    .await?;
    let (dispatched, is_error) = call(
        &client,
        tools::DISPATCH_JOB,
        json!({
            "agent": TEST_AGENT,
            "prompt": "Run the tests.",
            "workspace": {"kind": "directory", "path": repo},
        }),
        None,
    )
    .await?;
    assert!(!is_error, "{dispatched}");
    assert_eq!(
        dispatched["task"], "claude-code:8f2c-claude",
        "{dispatched}"
    );
    let job = dispatched["job"].as_u64().ok_or("no job id")?;

    let (waited, is_error) = call(
        &client,
        tools::WAIT_JOBS,
        json!({"task": "claude-code:8f2c-claude", "mode": "all", "timeout_s": 60}),
        None,
    )
    .await?;
    assert!(!is_error, "{waited}");
    assert_eq!(waited["finished"][0]["id"], job, "{waited}");
    assert_eq!(waited["finished"][0]["outcome"], "completed", "{waited}");
    let _ = client.cancel().await;

    let task = cluster
        .api()?
        .get("/api/v1/tasks/claude-code:8f2c-claude")
        .await?;
    assert_eq!(
        task["dispatcher"],
        json!({"kind": "claude-code", "sessionId": "8f2c-claude", "turnId": null}),
        "{task}"
    );

    cluster.shutdown().await
}

/// Checks through MCP: the evidence comes to the caller's machine, a result can be changed,
/// and `qarig report` writes it all down.
#[tokio::test]
async fn an_orchestrator_reads_the_checks_and_their_evidence() -> TestResult {
    let fake_codex = workspace_binary(&qarig(), "fake-codex")?;
    let cluster = TestCluster::start(&fake_codex).await?;
    qarig_testkit::write_fake_codex_script(
        &cluster.codex_home(),
        json!([[
            { "write": "shot.png", "hex": "89504e470d0a1a0a00" },
            { "tool": "report_checks", "args": { "results": [{ "id": "A1", "status": "passed", "observation": "opens" }] } },
            { "tool": "report_checks", "args": { "results": [{
                "id": "A2", "status": "failed", "baseline": "passed", "observation": "<b>does not close</b>",
                "evidence": [{ "path": "shot.png", "description": "Still [open](x)" }]
            }] } },
            { "final": "done" }
        ]]),
    )?;
    cluster.write_client_config()?;
    cluster.node_online().await?;
    let home = cluster.data_dir();
    let client = connect(&home, &[]).await?;
    let (dispatched, error) = call(
        &client,
        tools::DISPATCH_JOB,
        json!({
            "agent": TEST_AGENT, "prompt": "Accept it.", "task": "mr-1",
            "workspace": { "kind": "directory", "path": cluster.workspace() },
            "checks": [{ "id": "A1", "title": "It opens" }, { "id": "A2", "title": "It closes" }]
        }),
        None,
    )
    .await?;
    assert!(!error, "{dispatched}");
    let job = dispatched["job"].clone();
    call(
        &client,
        tools::WAIT_JOBS,
        json!({ "jobs": [job], "timeout_s": 60 }),
        None,
    )
    .await?;

    // The file may still be on its way when the job ends.
    let mut report = Value::Null;
    for _ in 0..100 {
        (report, _) = call(
            &client,
            tools::GET_REPORT,
            json!({ "job": job, "not_passed": true }),
            None,
        )
        .await?;
        if report["checks"][0]["evidence"][0]["localPath"].is_string() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    assert_eq!(
        report["checks"].as_array().map(Vec::len),
        Some(1),
        "{report}"
    );
    let path = report["checks"][0]["evidence"][0]["localPath"]
        .as_str()
        .ok_or("no local path")?;
    assert!(Path::new(path).starts_with(home.join("downloads")) && path.ends_with(".png"));
    assert!(std::fs::read(path)?.starts_with(b"\x89PNG"));

    let (error_text, error) = call(&client, tools::GET_REPORT, json!({}), None).await?;
    assert!(error, "{error_text}");
    let (changed, error) = call(
        &client,
        tools::REVIEW_CHECK,
        json!({ "job": job, "check": "A2", "status": "passed", "reason": "wrong window" }),
        None,
    )
    .await?;
    assert!(
        !error && changed["counts"]["verdict"] == "passed",
        "{changed}"
    );

    let out = home.join("report");
    let output = tokio::process::Command::new(qarig())
        .env("QARIG_HOME", &home)
        .env_remove("QARIG_JOB_ID")
        .args(["report", "--task", "mr-1", "--out"])
        .arg(&out)
        .output()
        .await?;
    assert!(output.status.success(), "{output:?}");
    let text = std::fs::read_to_string(out.join("report.md"))?;
    for part in [
        "| A2 It closes | passed (changed) |",
        "wrong window",
        "&lt;b>does not close",
        "(evidence/",
    ] {
        assert!(text.contains(part), "{part}: {text}");
    }
    assert!(
        !text.contains("[open](x)"),
        "an agent's text makes no links: {text}"
    );
    client.cancel().await?;
    cluster.shutdown().await
}
