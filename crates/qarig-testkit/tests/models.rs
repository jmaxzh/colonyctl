//! Which model a job runs with, end to end: a hub, a node and fake-codex, which lists its
//! models as Codex does.

use std::path::{Path, PathBuf};

use qarig_testkit::{
    FAKE_CODEX_SCENARIO_FILE_NAME, TEST_AGENT, TestCluster, TestResult, fake_codex, hub_config,
};
use serde_json::{Value, json};

async fn cluster(prepare: impl FnOnce(&Path)) -> TestResult<(TestCluster, PathBuf)> {
    let cluster = TestCluster::start_with_node(&fake_codex!(), hub_config()?, |_, codex_home| {
        std::fs::create_dir_all(codex_home).unwrap_or_else(|e| panic!("{e}"));
        write_models(codex_home, None).unwrap_or_else(|e| panic!("{e}"));
        prepare(codex_home);
    })
    .await?;
    cluster.node_online().await?;
    let repo = cluster.workspace().join("repo");
    std::fs::create_dir_all(&repo)?;
    // As nodes report it: on macOS the temporary directory has another name.
    let repo = qarig_platform::paths::plain(&qarig_platform::paths::resolve(&repo)?);
    Ok((cluster, repo))
}

/// fake-codex completes jobs and lists `models` (`None`: its own list).
fn write_models(codex_home: &Path, models: Option<&[&str]>) -> TestResult {
    let models: Option<Vec<Value>> = models.map(|ids| {
        ids.iter()
            .map(|id| json!({ "id": id, "model": id, "hidden": false }))
            .collect()
    });
    let settings = json!({ "scenario": "success", "models": models });
    std::fs::write(
        codex_home.join(FAKE_CODEX_SCENARIO_FILE_NAME),
        settings.to_string(),
    )?;
    Ok(())
}

/// The parameters of the last request `method` a job's Codex got.
fn last(cluster: &TestCluster, method: &str) -> Value {
    cluster
        .fake_codex_log()
        .iter()
        .rev()
        .find(|entry| entry["recv"]["method"] == method)
        .map(|entry| entry["recv"]["params"].clone())
        .unwrap_or_default()
}

/// Codex's own default is another family; hidden models are not taken, however new.
#[tokio::test]
async fn a_job_without_a_model_gets_the_newest_sol() -> TestResult {
    let (cluster, repo) = cluster(|_| {}).await?;
    let api = cluster.api()?;
    let nodes = api.get("/api/v1/nodes").await?;
    let codex = &nodes[0]["runtimes"][0];
    assert_eq!(codex["automaticModel"], "gpt-6.2-sol", "{codex}");
    let ids: Vec<&str> = codex["models"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|m| m["id"].as_str())
        .collect();
    assert_eq!(ids, ["gpt-6.3-astra", "gpt-6-sol", "gpt-6.2-sol"]);
    let agents = api.get("/api/v1/agents").await?;
    let agent = agents
        .as_array()
        .into_iter()
        .flatten()
        .find(|a| a["name"] == TEST_AGENT);
    assert_eq!(agent.map(|a| &a["nodes"]), Some(&json!(["local"])));

    let job = api.dispatch(TEST_AGENT, "Run.", &repo, json!({})).await?;
    let view = api.finished(job).await?;
    assert_eq!(view["outcome"], "completed", "{view}");
    assert_eq!(view["model"], "gpt-6.2-sol", "{view}");
    assert_eq!(last(&cluster, "thread/start")["model"], "gpt-6.2-sol");
    cluster.shutdown().await
}

#[tokio::test]
async fn a_dispatch_chooses_model_and_effort() -> TestResult {
    let (cluster, repo) = cluster(|_| {}).await?;
    let api = cluster.api()?;
    let chosen = json!({ "model": "gpt-6-sol", "effort": "high" });
    let job = api.dispatch(TEST_AGENT, "Run.", &repo, chosen).await?;
    assert_eq!(api.finished(job).await?["model"], "gpt-6-sol");
    assert_eq!(last(&cluster, "thread/start")["model"], "gpt-6-sol");
    assert_eq!(last(&cluster, "turn/start")["effort"], "high");

    let refused = |more: Value| {
        let mut body = json!({
            "agent": TEST_AGENT, "prompt": "Run.", "dispatcher": { "kind": "cli" },
            "workspace": { "kind": "directory", "path": repo },
        });
        if let (Some(body), Some(more)) = (body.as_object_mut(), more.as_object()) {
            body.extend(more.clone());
        }
        let api = cluster.api();
        async move { api?.post("/api/v1/jobs", &body).await }
    };
    // At once, and with what there is, instead of a job that waits or fails.
    let (status, body) = refused(json!({ "model": "gpt-9-sol" })).await?;
    assert_eq!(status, 422, "{body}");
    assert_eq!(body["missing"][0]["requirement"], "model", "{body}");
    let message = body["message"].as_str().unwrap_or_default();
    assert!(message.contains("gpt-6.2-sol"), "{message}");
    let (status, body) = refused(json!({ "effort": "enormous" })).await?;
    assert_eq!(
        (status, &body["missing"][0]["value"]),
        (422, &json!("effort enormous"))
    );
    let (status, body) = refused(json!({ "model": "--config" })).await?;
    assert_eq!((status, &body["field"]), (400, &json!("model")));
    cluster.shutdown().await
}

/// The names in Codex's list mean nothing to a provider of the user's own.
#[tokio::test]
async fn an_own_provider_keeps_its_own_model() -> TestResult {
    let (cluster, repo) = cluster(|codex_home| {
        let config = "model = \"qwen\"\nmodel_provider = \"mine\"\n";
        std::fs::write(codex_home.join("config.toml"), config).unwrap_or_else(|e| panic!("{e}"));
    })
    .await?;
    let api = cluster.api()?;
    let nodes = api.get("/api/v1/nodes").await?;
    let codex = &nodes[0]["runtimes"][0];
    assert_eq!(
        (&codex["automaticModel"], &codex["models"]),
        (&Value::Null, &json!([]))
    );
    let job = api.dispatch(TEST_AGENT, "Run.", &repo, json!({})).await?;
    assert_eq!(api.finished(job).await?["outcome"], "completed");
    assert_eq!(last(&cluster, "thread/start")["model"], Value::Null);
    cluster.shutdown().await
}

/// A newer model counts from the next job on, without a restart. A session goes on with the
/// one it ran with; a new session takes the newest.
#[tokio::test]
async fn a_session_keeps_its_model_when_there_is_a_newer_one() -> TestResult {
    let (cluster, repo) = cluster(|_| {}).await?;
    let api = cluster.api()?;
    let first = api.dispatch(TEST_AGENT, "Run.", &repo, json!({})).await?;
    api.finished(first).await?;
    write_models(&cluster.codex_home(), Some(&["gpt-6.2-sol", "gpt-7-sol"]))?;

    let go_on = |more: Value| {
        let mut body = json!({ "prompt": "Again.", "dispatcher": { "kind": "cli" } });
        if let (Some(body), Some(more)) = (body.as_object_mut(), more.as_object()) {
            body.extend(more.clone());
        }
        let api = cluster.api();
        async move {
            api?.post(&format!("/api/v1/jobs/{first}/continue"), &body)
                .await
        }
    };
    let (status, body) = go_on(json!({ "model": "gpt-7-sol" })).await?;
    assert_eq!((status, &body["field"]), (400, &json!("model")), "{body}");
    let (status, body) = go_on(json!({ "effort": "medium" })).await?;
    assert_eq!(status, 201, "{body}");
    let job = body["job"].as_u64().unwrap_or_default();
    assert_eq!(api.finished(job).await?["model"], "gpt-6.2-sol");
    assert_eq!(last(&cluster, "thread/fork")["model"], "gpt-6.2-sol");
    assert_eq!(last(&cluster, "turn/start")["effort"], "medium");
    let (status, body) = go_on(json!({ "newSession": true })).await?;
    assert_eq!(status, 201, "{body}");
    let job = body["job"].as_u64().unwrap_or_default();
    assert_eq!(api.finished(job).await?["outcome"], "completed");
    assert_eq!(last(&cluster, "thread/start")["model"], "gpt-7-sol");
    cluster.shutdown().await
}
