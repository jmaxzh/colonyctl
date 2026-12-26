//! Commands without an agent (`POST /api/v1/commands`), end to end: a hub, a node and real
//! programs.

use std::path::{Path, PathBuf};
use std::time::Duration;

use qarig_testkit::{
    TEST_AGENT, TestCluster, TestResult, eventually, fake_codex, hub_config, running_process,
    test_node, write_fake_codex_scenario,
};
use serde_json::{Value, json};

const WAIT: Duration = Duration::from_secs(30);

/// A cluster whose node says `(allow_commands, allow_commands_on_hub)`, and a directory.
async fn cluster(allowed: (bool, bool)) -> TestResult<(TestCluster, PathBuf)> {
    let cluster =
        TestCluster::start_with_node(&fake_codex!(), hub_config()?, |options, codex_home| {
            write_fake_codex_scenario(codex_home, "success").unwrap_or_else(|e| panic!("{e}"));
            options.config.node.max_parallel = 1;
            options.config.policy.allow_commands = allowed.0;
            options.config.policy.allow_commands_on_hub = allowed.1;
        })
        .await?;
    cluster.node_online().await?;
    let dir = cluster.workspace().join("repo");
    std::fs::create_dir_all(&dir)?;
    let dir = qarig_platform::paths::plain(&qarig_platform::paths::resolve(&dir)?);
    Ok((cluster, dir))
}

async fn run(cluster: &TestCluster, dir: &Path, command: &[&str]) -> TestResult<(u16, Value)> {
    let body = json!({
        "command": command,
        "node": "local",
        "workspace": { "kind": "directory", "path": dir },
        "dispatcher": { "kind": "cli" },
    });
    cluster.api()?.post("/api/v1/commands", &body).await
}

async fn started(cluster: &TestCluster, dir: &Path, command: &[&str]) -> TestResult<u64> {
    let (status, body) = run(cluster, dir, command).await?;
    assert_eq!(status, 201, "{body}");
    body["job"].as_u64().ok_or_else(|| "no job".into())
}

/// The output and the exit code come back, no agent is started, and nothing reads the
/// arguments as a shell would.
#[tokio::test]
async fn a_command_brings_back_its_output_and_exit_code() -> TestResult {
    let (cluster, dir) = cluster((true, true)).await?;
    let api = cluster.api()?;
    let agents_before = cluster.fake_codex_log().len();
    let job = started(&cluster, &dir, &["git", "--version"]).await?;
    let view = api.finished(job).await?;
    assert_eq!(view["outcome"], "completed", "{view}");
    assert_eq!(
        (&view["verdict"], &view["agent"]),
        (&json!("passed"), &json!("command"))
    );
    assert_eq!(view["title"], "git --version");
    let message = view["untrusted"]["finalMessage"]
        .as_str()
        .unwrap_or_default();
    assert!(
        message.starts_with("exit code 0\n\ngit version "),
        "{message}"
    );

    // Its standard error counts as well.
    let job = started(&cluster, &dir, &["git", "rev-parse", "x | echo hacked"]).await?;
    let view = api.finished(job).await?;
    assert_eq!(
        (&view["outcome"], &view["verdict"]),
        (&json!("completed"), &json!("failed"))
    );
    assert_eq!(
        view["untrusted"]["verdictSummary"], "exit code 128",
        "{view}"
    );
    let message = view["untrusted"]["finalMessage"]
        .as_str()
        .unwrap_or_default();
    // git says it in the language of the machine.
    assert!(message.contains(".git"), "{message}");
    let steps = api.steps(job).await?;
    let result = steps
        .iter()
        .find(|s| s["untrusted"]["kind"] == "tool_result")
        .ok_or("no result step")?;
    assert_eq!(result["untrusted"]["exitCode"], 128, "{result}");

    let job = started(&cluster, &dir, &["no-such-program-anywhere"]).await?;
    let view = api.finished(job).await?;
    assert_eq!(view["outcome"], "infra_error", "{view}");
    let error = view["untrusted"]["error"].as_str().unwrap_or_default();
    assert!(error.contains("no-such-program-anywhere"), "{error}");
    // No agent, and no look at its quota either.
    assert_eq!(cluster.fake_codex_log().len(), agents_before);
    // It has no session to go on from.
    let again = json!({ "prompt": "Again.", "dispatcher": { "kind": "cli" } });
    let (status, body) = api
        .post(&format!("/api/v1/jobs/{job}/continue"), &again)
        .await?;
    assert_eq!(status, 409, "{body}");
    cluster.shutdown().await
}

/// Commands and agents do not take each other's places. Stopping one ends its processes.
#[tokio::test]
async fn a_long_command_keeps_no_agent_waiting_and_can_be_stopped() -> TestResult {
    let (cluster, dir) = cluster((true, true)).await?;
    let api = cluster.api()?;
    let test_node = test_node!().to_string_lossy().into_owned();
    let hold = |name: &str| dir.join(name).to_string_lossy().into_owned();
    let (held, go) = (hold("held"), hold("go"));
    let long = started(&cluster, &dir, &[&test_node, "hold", &held, &go]).await?;
    eventually(WAIT, || async { Path::new(&held).exists().then_some(()) }).await?;
    // The node runs one agent at a time, and this is not one.
    let agent = api.dispatch(TEST_AGENT, "Run.", &dir, json!({})).await?;
    assert_eq!(api.finished(agent).await?["outcome"], "completed");
    let view = api.job(long).await?;
    assert_eq!(view["state"], "running", "{view}");

    let pid: u32 = cluster.node_db()?.query_row(
        "SELECT pid FROM launches WHERE job = ?1",
        [i64::try_from(long)?],
        |r| r.get(0),
    )?;
    assert!(running_process(pid).is_some());
    let stop = json!({ "by": { "kind": "cli" } });
    let (status, body) = api
        .post(&format!("/api/v1/jobs/{long}/stop"), &stop)
        .await?;
    assert_eq!(status, 200, "{body}");
    let view = api.finished(long).await?;
    assert_eq!(
        (&view["outcome"], &view["verdict"]),
        (&json!("stopped"), &Value::Null)
    );
    assert!(running_process(pid).is_none());
    cluster.shutdown().await
}

/// The machine's owner decides, and for the hub's own machine once more.
#[tokio::test]
async fn commands_need_the_owners_permission() -> TestResult {
    for allowed in [(false, false), (true, false), (false, true)] {
        let (cluster, dir) = cluster(allowed).await?;
        let nodes = cluster.api()?.get("/api/v1/nodes").await?;
        assert_eq!(nodes[0]["commands"], false, "{allowed:?}");
        let (status, body) = run(&cluster, &dir, &["git", "--version"]).await?;
        assert_eq!(status, 422, "{allowed:?}: {body}");
        assert_eq!(body["missing"][0]["requirement"], "commands", "{body}");
        cluster.shutdown().await?;
    }
    Ok(())
}
