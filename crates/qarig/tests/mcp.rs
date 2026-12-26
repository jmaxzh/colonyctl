//! `qarig mcp` as an MCP client sees it: the binary started over stdio, talking to a
//! fake API (`docs/api.md` §6, §7).

mod common;

use std::path::Path;

use common::{FakeApi, error, finished_job, running_job, to_value};
use qarig_protocol::api::mcp::{MAX_STEP_TEXT_BYTES, tools};
use qarig_protocol::api::{
    DispatchResponse, ErrorDetail, JobActionResponse, StepList, StepView, WaitResponse,
};
use qarig_protocol::domain::JobState;
use qarig_protocol::ids::{AttemptNo, JobId, TaskId};
use qarig_protocol::steps::StepPayload;
use rmcp::ServiceExt;
use rmcp::model::{
    CallToolRequestParams, CallToolResult, ContentBlock, MetaObject, RequestMetaObject,
};
use rmcp::service::{RoleClient, RunningService};
use rmcp::transport::{ConfigureCommandExt, TokioChildProcess};
use serde_json::{Map, Value, json};

type Client = RunningService<RoleClient, ()>;

async fn connect(home: &Path, env: &[(&str, &str)]) -> Client {
    let command = tokio::process::Command::new(common::binary()).configure(|cmd| {
        cmd.arg("mcp")
            .env("QARIG_HOME", home)
            .env_remove("CLAUDE_CODE_SESSION_ID")
            .env_remove("QARIG_JOB_ID")
            .env_remove("RUST_LOG");
        for (name, value) in env {
            cmd.env(name, value);
        }
    });
    let transport = TokioChildProcess::new(command).unwrap_or_else(|e| panic!("spawn: {e}"));
    ().serve(transport)
        .await
        .unwrap_or_else(|e| panic!("initialize: {e}"))
}

fn object(value: Value) -> Map<String, Value> {
    match value {
        Value::Object(map) => map,
        other => panic!("not an object: {other}"),
    }
}

async fn call(client: &Client, name: &'static str, arguments: Value) -> CallToolResult {
    call_with_meta(client, name, arguments, None).await
}

async fn call_with_meta(
    client: &Client,
    name: &'static str,
    arguments: Value,
    meta: Option<Value>,
) -> CallToolResult {
    let mut params = CallToolRequestParams::new(name).with_arguments(object(arguments));
    if let Some(meta) = meta {
        params.meta = Some(RequestMetaObject(MetaObject(object(meta))));
    }
    client
        .call_tool(params)
        .await
        .unwrap_or_else(|e| panic!("{name}: a JSON-RPC error instead of a tool result: {e}"))
}

/// The tool result's text, parsed as JSON, and whether it is an error.
fn result_json(result: &CallToolResult) -> (Value, bool) {
    let text = match result.content.as_slice() {
        [ContentBlock::Text(text)] => text.text.clone(),
        other => panic!("expected one text block: {other:?}"),
    };
    let value = serde_json::from_str(&text).unwrap_or_else(|e| panic!("not JSON ({e}): {text}"));
    (value, result.is_error == Some(true))
}

fn schemas_dir() -> std::path::PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs/schemas")
}

#[tokio::test]
async fn the_tools_and_their_parameter_schemas() {
    let home = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
    let client = connect(home.path(), &[]).await;
    let info = client.peer_info().map(|i| i.server_info.clone());
    assert_eq!(
        info.and_then(|i| i.map(|i| i.name)).as_deref(),
        Some("qarig")
    );

    let listed = client
        .list_all_tools()
        .await
        .unwrap_or_else(|e| panic!("{e}"));
    let names: Vec<&str> = listed.iter().map(|t| t.name.as_ref()).collect();
    assert_eq!(
        names,
        [
            tools::LIST_AGENTS,
            tools::LIST_NODES,
            tools::LIST_JOBS,
            tools::GET_JOB,
            tools::GET_JOB_STEPS,
            tools::DISPATCH_JOB,
            tools::RUN_COMMAND,
            tools::WAIT_JOBS,
            tools::STOP_JOB,
            tools::CANCEL_JOB,
            tools::GET_REPORT,
            tools::REVIEW_CHECK,
            tools::SEND_MESSAGE,
            tools::CONTINUE_JOB,
        ]
    );
    // Parameters are the published schemas (docs/schemas/mcp-*.json), without their
    // top-level title and description.
    let published = [
        (tools::LIST_JOBS, "mcp-list-jobs"),
        (tools::GET_JOB, "mcp-get-job"),
        (tools::GET_JOB_STEPS, "mcp-get-job-steps"),
        (tools::DISPATCH_JOB, "mcp-dispatch-job"),
        (tools::RUN_COMMAND, "mcp-run-command"),
        (tools::WAIT_JOBS, "mcp-wait-jobs"),
        (tools::STOP_JOB, "mcp-stop-job"),
        (tools::CANCEL_JOB, "mcp-stop-job"),
        (tools::GET_REPORT, "mcp-get-report"),
        (tools::REVIEW_CHECK, "mcp-review-check"),
        (tools::SEND_MESSAGE, "mcp-send-message"),
        (tools::CONTINUE_JOB, "mcp-continue-job"),
    ];
    for tool in &listed {
        let schema = Value::Object(tool.input_schema.as_ref().clone());
        assert!(tool.description.as_deref().is_some_and(|d| !d.is_empty()));
        // Notes for developers stay out of what models read.
        let text = schema.to_string();
        assert!(!text.contains("highestJobId"), "{}", tool.name);
        assert!(!text.contains("[`"), "{}: a rustdoc link", tool.name);
        match published.iter().find(|(name, _)| *name == tool.name) {
            Some((_, file)) => {
                let text = std::fs::read_to_string(schemas_dir().join(format!("{file}.json")))
                    .unwrap_or_else(|e| panic!("{file}: {e}"));
                let mut expected =
                    object(serde_json::from_str(&text).unwrap_or_else(|e| panic!("{e}")));
                expected.remove("title");
                expected.remove("description");
                assert_eq!(schema, Value::Object(expected), "{}", tool.name);
            }
            None => assert_eq!(
                schema,
                json!({"type": "object", "properties": {}}),
                "{}",
                tool.name
            ),
        }
    }
    let wait = listed.iter().find(|t| t.name == tools::WAIT_JOBS);
    let timeout = wait.map(|t| t.input_schema["properties"]["timeout_s"].clone());
    assert_eq!(
        timeout.as_ref().map(|t| t["maximum"].clone()),
        Some(json!(280))
    );
    let _ = client.cancel().await;
}

#[tokio::test]
async fn reads_map_onto_the_api() {
    let job = to_value(&finished_job(3));
    let served = job.clone();
    let long = "x".repeat(MAX_STEP_TEXT_BYTES + 100);
    let steps = to_value(&StepList {
        steps: vec![StepView {
            job: JobId::new(3),
            attempt: AttemptNo::FIRST,
            seq: 1,
            node_time: common::ts("2026-12-22T10:00:02Z"),
            truncated: false,
            untrusted: StepPayload::Message { markdown: long },
        }],
        next_after_seq: Some(1),
    });
    let api = FakeApi::start(move |r| match r.path.as_str() {
        "/api/v1/agents" | "/api/v1/nodes" => (200, json!([])),
        "/api/v1/jobs" => (200, json!({"jobs": [served.clone()], "nextBefore": null})),
        "/api/v1/jobs/3" => (200, served.clone()),
        "/api/v1/jobs/3/steps" => (200, steps.clone()),
        _ => error(
            ErrorDetail::NotFound {
                entity: "job".into(),
                id: "4".into(),
            },
            "no job #4",
        ),
    });
    let home = api.home();
    let client = connect(home.path(), &[]).await;

    let (value, is_error) = result_json(&call(&client, tools::LIST_AGENTS, json!({})).await);
    assert!(!is_error);
    assert_eq!(value, json!([]));
    let (value, _) = result_json(&call(&client, tools::LIST_NODES, json!({})).await);
    assert_eq!(value, json!([]));

    let (value, _) = result_json(
        &call(
            &client,
            tools::LIST_JOBS,
            json!({"task": "cli:t", "state": "finished", "limit": 2}),
        )
        .await,
    );
    assert_eq!(value["jobs"][0], job);
    let (value, _) = result_json(&call(&client, tools::GET_JOB, json!({"job": 3})).await);
    assert_eq!(value, job);

    let (value, _) = result_json(
        &call(
            &client,
            tools::GET_JOB_STEPS,
            json!({"job": 3, "tail": 5, "kinds": ["message", "error"]}),
        )
        .await,
    );
    let step = &value["steps"][0];
    assert_eq!(
        step["untrusted"]["markdown"].as_str().map(str::len),
        Some(MAX_STEP_TEXT_BYTES)
    );
    assert_eq!(step["truncated"], true);
    assert_eq!(value["nextAfterSeq"], 1);

    // Errors are tool results with the API error, never JSON-RPC errors.
    let (value, is_error) = result_json(&call(&client, tools::GET_JOB, json!({"job": 4})).await);
    assert!(is_error);
    assert_eq!(value["code"], "not_found");
    let (value, is_error) =
        result_json(&call(&client, tools::GET_JOB, json!({"job": "four"})).await);
    assert!(is_error);
    assert_eq!(value["code"], "invalid_request");

    let requests = api.requests();
    let list = requests.iter().find(|r| r.path == "/api/v1/jobs");
    let list = list.unwrap_or_else(|| panic!("no list request"));
    assert_eq!(list.query("task"), Some("cli:t"));
    assert_eq!(list.query("state"), Some("finished"));
    assert_eq!(list.query("limit"), Some("2"));
    let steps = requests.iter().find(|r| r.path.ends_with("/steps"));
    let steps = steps.unwrap_or_else(|| panic!("no steps request"));
    assert_eq!(steps.query("tail"), Some("5"));
    assert_eq!(steps.query("kinds"), Some("message,error"));
    // A tail without a limit asks for the whole tail.
    assert_eq!(steps.query("limit"), Some("5"));
    // The failed parse never reached the API.
    assert_eq!(
        requests
            .iter()
            .filter(|r| r.path == "/api/v1/jobs/4")
            .count(),
        1
    );
    let _ = client.cancel().await;
}

/// `list_jobs` keeps the orchestrator's context small: 20 jobs unless asked otherwise,
/// agent-written text cut to 1 KiB per field and marked.
#[tokio::test]
async fn list_jobs_returns_short_results() {
    let mut job = to_value(&finished_job(3));
    job["untrusted"]["finalMessage"] = json!("m".repeat(16 * 1024));
    job["untrusted"]["nowDoing"] = json!("n".repeat(2 * 1024));
    let served = job.clone();
    let api = FakeApi::start(move |_| (200, json!({"jobs": [served.clone()], "nextBefore": null})));
    let home = api.home();
    let client = connect(home.path(), &[]).await;
    let (value, is_error) = result_json(&call(&client, tools::LIST_JOBS, json!({})).await);
    assert!(!is_error);
    let untrusted = &value["jobs"][0]["untrusted"];
    assert_eq!(untrusted["finalMessage"].as_str().map(str::len), Some(1024));
    assert_eq!(untrusted["finalMessageTruncated"], true);
    assert_eq!(untrusted["nowDoing"].as_str().map(str::len), Some(1024));
    assert_eq!(untrusted["truncated"], true);
    let requests = api.requests();
    assert_eq!(requests[0].query("limit"), Some("20"));
    let _ = client.cancel().await;
}

#[tokio::test]
async fn dispatch_identifies_the_codex_turn() {
    let response = to_value(&DispatchResponse {
        job: JobId::new(8),
        task: TaskId::new("codex:th-1"),
        state: JobState::Queued,
        deduplicated: false,
    });
    let served = response.clone();
    let api = FakeApi::start(move |r| match r.path.as_str() {
        "/api/v1/jobs" => (201, served.clone()),
        path if path.ends_with("/stop") || path.ends_with("/cancel") => (
            200,
            to_value(&JobActionResponse {
                job: running_job(8),
                changed: true,
            }),
        ),
        _ => (500, json!({"code": "internal", "message": "?"})),
    });
    let home = api.home();
    let client = connect(home.path(), &[("CLAUDE_CODE_SESSION_ID", "cc-1")]).await;
    let arguments = json!({
        "agent": "tester",
        "prompt": "Run the tests.",
        "workspace": {"kind": "directory", "path": "/work/repo"},
        "node": "win-laptop",
        "requires": {"resources": ["phone"]},
        "client_request_id": "k-1",
        "timeout_s": 600
    });
    let codex_meta = json!({"x-codex-turn-metadata": {"thread_id": "th-1", "turn_id": "tu-1"}});
    let (value, is_error) = result_json(
        &call_with_meta(
            &client,
            tools::DISPATCH_JOB,
            arguments.clone(),
            Some(codex_meta.clone()),
        )
        .await,
    );
    assert!(!is_error, "{value}");
    assert_eq!(value, response);
    // Without Codex metadata: the Claude Code session that started the server.
    result_json(&call(&client, tools::DISPATCH_JOB, arguments).await);
    result_json(
        &call_with_meta(
            &client,
            tools::STOP_JOB,
            json!({"job": 8, "reason": "enough"}),
            Some(codex_meta),
        )
        .await,
    );
    result_json(&call(&client, tools::CANCEL_JOB, json!({"job": 8})).await);

    let requests = api.requests();
    let body = &requests[0].body;
    assert_eq!(
        body["dispatcher"],
        json!({"kind": "codex", "sessionId": "th-1", "turnId": "tu-1"})
    );
    assert_eq!(body["clientRequestId"], "k-1");
    assert_eq!(body["timeoutS"], 600);
    assert_eq!(body["node"], "win-laptop");
    assert_eq!(body["requires"]["resources"], json!(["phone"]));
    assert_eq!(
        body["workspace"],
        json!({"kind": "directory", "path": "/work/repo"})
    );
    assert_eq!(
        requests[1].body["dispatcher"],
        json!({"kind": "claude-code", "sessionId": "cc-1", "turnId": null})
    );
    assert_eq!(requests[2].path, "/api/v1/jobs/8/stop");
    assert_eq!(
        requests[2].body,
        json!({"reason": "enough", "by": {"kind": "codex", "sessionId": "th-1", "turnId": "tu-1"}})
    );
    assert_eq!(requests[3].path, "/api/v1/jobs/8/cancel");
    assert_eq!(requests[3].body["by"]["kind"], "claude-code");
    let _ = client.cancel().await;
}

#[tokio::test]
async fn dispatch_is_refused_inside_a_job() {
    let api = FakeApi::start(|_| (200, json!([])));
    let home = api.home();
    let client = connect(home.path(), &[("QARIG_JOB_ID", "5")]).await;
    let arguments = json!({
        "agent": "tester",
        "prompt": "x",
        "workspace": {"kind": "directory", "path": "/w"}
    });
    let (value, is_error) = result_json(&call(&client, tools::DISPATCH_JOB, arguments).await);
    assert!(is_error);
    assert_eq!(value["code"], "dispatch_inside_job");
    // Reading still works inside a job.
    let (_, is_error) = result_json(&call(&client, tools::LIST_AGENTS, json!({})).await);
    assert!(!is_error);
    assert!(api.requests().iter().all(|r| r.path != "/api/v1/jobs"));
    let _ = client.cancel().await;
}

#[tokio::test]
async fn wait_is_checked_before_it_is_sent() {
    let api = FakeApi::start(|r| {
        let response = WaitResponse {
            finished: vec![finished_job(1)],
            pending: vec![JobId::new(2)],
            timed_out: false,
            retry_after_s: Some(5),
            attention: Vec::new(),
            attention_cursor: 0,
        };
        assert_eq!(r.body["mode"], "all");
        (200, to_value(&response))
    });
    let home = api.home();
    let client = connect(home.path(), &[]).await;

    let (value, is_error) = result_json(
        &call(
            &client,
            tools::WAIT_JOBS,
            json!({"jobs": [1, 2], "mode": "all", "timeout_s": 281}),
        )
        .await,
    );
    assert!(is_error);
    assert_eq!(value["code"], "invalid_request");
    assert_eq!(value["field"], "timeout_s");
    // Said with the MCP parameter's name.
    assert!(
        value["message"]
            .as_str()
            .is_some_and(|m| m.contains("timeout_s") && !m.contains("timeoutS")),
        "{value}"
    );
    // A bad value is not a field name.
    let (value, is_error) =
        result_json(&call(&client, tools::LIST_JOBS, json!({"state": "done"})).await);
    assert!(is_error);
    assert_eq!(value["code"], "invalid_request");
    assert_eq!(value["field"], Value::Null, "{value}");
    let (value, _) =
        result_json(&call(&client, tools::LIST_JOBS, json!({"stat": "running"})).await);
    assert_eq!(value["field"], "stat", "{value}");
    let (value, is_error) = result_json(
        &call(
            &client,
            tools::WAIT_JOBS,
            json!({"jobs": [1], "task": "t", "timeout_s": 10}),
        )
        .await,
    );
    assert!(is_error);
    assert_eq!(value["field"], "jobs");
    assert!(api.requests().is_empty());

    let (value, is_error) = result_json(
        &call(
            &client,
            tools::WAIT_JOBS,
            json!({"jobs": [1, 2], "mode": "all", "timeout_s": 30}),
        )
        .await,
    );
    assert!(!is_error, "{value}");
    assert_eq!(value["pending"], json!([2]));
    assert_eq!(
        value["finished"][0]["untrusted"]["finalMessage"],
        "All tests passed."
    );
    assert_eq!(api.requests()[0].body["timeoutS"], 30);
    let _ = client.cancel().await;
}

#[tokio::test]
async fn an_unreachable_hub_is_a_tool_error() {
    let home = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
    let client = connect(home.path(), &[]).await;
    // The server starts without a hub; every call reports it.
    let (value, is_error) = result_json(&call(&client, tools::LIST_NODES, json!({})).await);
    assert!(is_error);
    assert_eq!(value["code"], "hub_unreachable");
    common::write_home(home.path(), common::closed_port());
    let (value, is_error) = result_json(&call(&client, tools::GET_JOB, json!({"job": 1})).await);
    assert!(is_error);
    assert_eq!(value["code"], "hub_unreachable");
    let _ = client.cancel().await;
}
