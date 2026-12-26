//! What a job waits for until somebody does something at the machine: a locked screen, an
//! agent nobody is logged in to. A hub, a node and fake-codex.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use qarig_node::ScreenLock;
use qarig_protocol::ids::ResourceName;
use qarig_testkit::{
    FAKE_CODEX_SCENARIO_FILE_NAME, TEST_AGENT, TestCluster, TestResult, eventually, fake_codex,
    hub_config,
};
use serde_json::{Value, json};

const WAIT: Duration = Duration::from_secs(30);

fn write_login(codex_home: &Path, logged_in: bool) -> TestResult {
    std::fs::create_dir_all(codex_home)?;
    let settings = json!({ "scenario": "success", "loggedOut": !logged_in });
    std::fs::write(
        codex_home.join(FAKE_CODEX_SCENARIO_FILE_NAME),
        settings.to_string(),
    )?;
    Ok(())
}

/// A cluster whose node has a `screen` that `locked` locks, and a directory to work in.
async fn cluster(locked: &Arc<AtomicBool>, logged_in: bool) -> TestResult<(TestCluster, PathBuf)> {
    let locked = Arc::clone(locked);
    let cluster =
        TestCluster::start_with_node(&fake_codex!(), hub_config()?, |options, codex_home| {
            write_login(codex_home, logged_in).unwrap_or_else(|e| panic!("{e}"));
            let screen = toml::from_str("description = \"desktop\"");
            options.config.resources.insert(
                ResourceName::new("screen"),
                screen.unwrap_or_else(|e| panic!("{e}")),
            );
            options.config.node.max_parallel = 2;
            options.screen_lock = ScreenLock::new(move || Some(locked.load(Ordering::SeqCst)));
            options.look_again = Duration::from_secs(1);
        })
        .await?;
    cluster.node_online().await?;
    let repo = cluster.workspace().join("repo");
    std::fs::create_dir_all(&repo)?;
    Ok((cluster, repo))
}

async fn wait(cluster: &TestCluster, job: u64, cursor: Value, timeout_s: u32) -> TestResult<Value> {
    let request = json!({ "jobs": [job], "attention": cursor, "timeoutS": timeout_s });
    let (status, body) = cluster.api()?.post("/api/v1/wait", &request).await?;
    assert_eq!(status, 200, "{body}");
    Ok(body)
}

/// No agent is started for a screen nobody can see, whoever waits hears of it once, and the job
/// starts by itself. Jobs that do not need the screen run meanwhile.
#[tokio::test]
async fn a_job_waits_for_a_locked_screen() -> TestResult {
    let locked = Arc::new(AtomicBool::new(true));
    let (cluster, repo) = cluster(&locked, true).await?;
    let api = cluster.api()?;
    // With its first heartbeat; until then the node itself turns the job away.
    eventually(WAIT, || async {
        let nodes = api.get("/api/v1/nodes").await.ok()?;
        (nodes[0]["resources"][0]["locked"] == true).then_some(())
    })
    .await?;
    let more = json!({
        "requires": { "resources": ["screen"] },
        "checks": [{ "id": "A1", "title": "Opens" }],
    });
    let job = api.dispatch(TEST_AGENT, "Click.", &repo, more).await?;
    let woken = wait(&cluster, job, json!(0), 20).await?;
    let attention = &woken["attention"][0];
    assert_eq!(attention["kind"], "person_needed", "{woken}");
    assert_eq!(
        attention["waitingFor"]["reason"], "screen_locked",
        "{woken}"
    );
    assert_eq!(attention["waitingFor"]["node"], "local", "{woken}");
    // Not again for the same lock.
    let again = wait(&cluster, job, woken["attentionCursor"].clone(), 4).await?;
    assert_eq!(again["timedOut"], true, "{again}");
    let nodes = api.get("/api/v1/nodes").await?;
    let screen = &nodes[0]["resources"][0];
    assert_eq!(
        (&screen["state"], &screen["locked"]),
        (&json!("busy"), &json!(true))
    );

    let other = api.dispatch(TEST_AGENT, "Read.", &repo, json!({})).await?;
    assert_eq!(api.finished(other).await?["outcome"], "completed");
    assert_eq!(api.job(job).await?["attempts"], 0);

    locked.store(false, Ordering::SeqCst);
    let view = api.finished(job).await?;
    assert_eq!(
        (&view["outcome"], &view["attempts"]),
        (&json!("completed"), &json!(1))
    );
    let told = cluster.fake_codex_log().iter().any(|entry| {
        entry["recv"]["params"]["input"][0]["text"]
            .as_str()
            .is_some_and(|text| text.contains("If the screen gets locked"))
    });
    assert!(
        told,
        "the agent is told what to do when somebody locks the screen"
    );
    cluster.shutdown().await
}

/// Logging in is noticed without a restart, and "offline" is not what the job waits for.
#[tokio::test]
async fn a_job_waits_until_somebody_logged_in() -> TestResult {
    let (cluster, repo) = cluster(&Arc::default(), false).await?;
    let api = cluster.api()?;
    let job = api.dispatch(TEST_AGENT, "Run.", &repo, json!({})).await?;
    let woken = wait(&cluster, job, json!(0), 20).await?;
    let attention = &woken["attention"][0];
    assert_eq!(attention["kind"], "person_needed", "{woken}");
    assert_eq!(attention["waitingFor"]["reason"], "logged_out", "{woken}");
    write_login(&cluster.codex_home(), true)?;
    assert_eq!(api.finished(job).await?["outcome"], "completed");
    cluster.shutdown().await
}
