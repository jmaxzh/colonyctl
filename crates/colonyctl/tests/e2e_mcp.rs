//! `colonyctl mcp` against a real hub with its node running `fake-codex` (M1a
//! acceptance: an orchestrator dispatches through MCP and gets the result).

use std::path::{Path, PathBuf};

use colonyctl_protocol::api::mcp::{MAX_STEP_TEXT_BYTES, tools};
use colonyctl_testkit::{TEST_AGENT, TestCluster, TestResult, workspace_binary};
use rmcp::ServiceExt;
use rmcp::model::{
    CallToolRequestParams, CallToolResult, ContentBlock, MetaObject, RequestMetaObject,
};
use rmcp::service::{RoleClient, RunningService};
use rmcp::transport::{ConfigureCommandExt, TokioChildProcess};
use serde_json::{Map, Value, json};

type Client = RunningService<RoleClient, ()>;

fn colonyctl() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_colonyctl"))
}

async fn connect(home: &Path, env: &[(&str, &str)]) -> TestResult<Client> {
    let command = tokio::process::Command::new(colonyctl()).configure(|cmd| {
        cmd.arg("mcp")
            .env("COLONYCTL_HOME", home)
            .env_remove("CLAUDE_CODE_SESSION_ID")
            .env_remove("COLONYCTL_JOB_ID")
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
    let fake_codex = workspace_binary(&colonyctl(), "fake-codex")?;
    let cluster = TestCluster::start(&fake_codex).await?;
    colonyctl_testkit::write_fake_codex_scenario(&cluster.codex_home(), "long-message")?;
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

    // Inside a job (COLONYCTL_JOB_ID set by the node), dispatch is refused locally.
    let inside = connect(&home, &[("COLONYCTL_JOB_ID", &job.to_string())]).await?;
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
    let fake_codex = workspace_binary(&colonyctl(), "fake-codex")?;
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
