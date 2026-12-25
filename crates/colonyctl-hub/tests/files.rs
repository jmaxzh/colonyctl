//! The files nodes upload, over HTTP: they expire, can be uploaded again, and are refused
//! with a warning on the board when there is no room (protocol §9, ADR 0025); and
//! dispatches that name a repository.

mod common;

use std::time::Duration;

use colonyctl_protocol::Sha256Digest;
use colonyctl_protocol::ids::RepoName;
use colonyctl_protocol::node::{HubFrame, RepoInfo, StartJob};
use common::{DEFAULT_CONFIG, FakeNode, NodeSpec, TestHub, TestResult, WAIT, node_info};
use serde_json::{Value, json};

async fn start_job(node: &mut FakeNode) -> TestResult<StartJob> {
    match node.command().await? {
        HubFrame::StartJob(start) => Ok(start),
        other => Err(format!("expected start_job, got {other:?}").into()),
    }
}

/// The blob endpoint as the node of one connection sees it.
struct Blobs {
    base: String,
    token: String,
    client: reqwest::Client,
}

impl Blobs {
    fn of(hub: &TestHub, node: &FakeNode) -> Self {
        Self {
            base: format!("http://{}/v1/blobs", hub.hub.node_addr()),
            token: node.welcome.blob_token.to_hex(),
            client: reqwest::Client::new(),
        }
    }

    async fn get(&self, path: &str) -> TestResult<(u16, Vec<u8>)> {
        let response = self
            .client
            .get(format!("{}/{path}", self.base))
            .bearer_auth(&self.token)
            .send()
            .await?;
        Ok((response.status().as_u16(), response.bytes().await?.to_vec()))
    }

    async fn upload(&self, start: &StartJob, data: &[u8]) -> TestResult<(u16, Value)> {
        let response = self
            .client
            .put(format!(
                "{}/{}?job={}&attempt={}&leaseEpoch={}&offset=0&size={}",
                self.base,
                Sha256Digest::of(data).to_hex(),
                start.job.get(),
                start.attempt.get(),
                start.lease_epoch.get(),
                data.len()
            ))
            .bearer_auth(&self.token)
            .body(data.to_vec())
            .send()
            .await?;
        Ok((response.status().as_u16(), response.json().await?))
    }
}

#[tokio::test]
async fn an_expired_file_says_so_and_can_be_uploaded_again() -> TestResult {
    let hub = TestHub::start().await?;
    let token = hub.provision("win-laptop").await?;
    let spec = NodeSpec::new(token, node_info(&[]));
    let mut node = FakeNode::connect(&hub.hub.node_url(), spec.clone())
        .await?
        .map_err(|r| format!("{r:?}"))?;
    hub.api.dispatch_ok("tester", "x").await?;
    let start = start_job(&mut node).await?;
    let data = b"raw output";
    let sha = Sha256Digest::of(data).to_hex();
    let (status, answer) = Blobs::of(&hub, &node).upload(&start, data).await?;
    assert_eq!((status, answer["state"].as_str()), (200, Some("complete")));
    let file = hub.data_dir().join("blobs").join(&sha);
    assert!(file.is_file());

    // 31 days later the hub starts again and looks twice.
    let day = 24 * 3600 * 1000i64;
    hub.write_db(&format!(
        "UPDATE attempts SET phase = 'ended', outcome = 'completed',
                ended_at_ms = assigned_at_ms - 31 * {day}"
    ))?;
    hub.write_db("UPDATE jobs SET state = 'finished', outcome = 'completed', finished_at_ms = 1")?;
    hub.write_db(&format!(
        "UPDATE blobs SET held_at_ms = held_at_ms - 31 * {day}, created_at_ms = 1"
    ))?;
    let TestHub { hub, dir, .. } = hub;
    hub.shutdown().await?;
    let hub = TestHub::start_changed(dir, DEFAULT_CONFIG, |options| {
        options.files_interval = Duration::from_millis(100);
    })
    .await?;
    let deadline = tokio::time::Instant::now() + WAIT;
    while file.exists() {
        assert!(tokio::time::Instant::now() < deadline, "the file stays");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    let node = FakeNode::connect(&hub.hub.node_url(), spec)
        .await?
        .map_err(|r| format!("{r:?}"))?;
    let blobs = Blobs::of(&hub, &node);
    let (status, body) = blobs.get(&sha).await?;
    let body: Value = serde_json::from_slice(&body)?;
    assert_eq!(
        (status, body["code"].as_str()),
        (410, Some("expired")),
        "{body}"
    );
    let (status, body) = blobs.get(&format!("{sha}/status")).await?;
    let body: Value = serde_json::from_slice(&body)?;
    assert_eq!(
        (status, body["state"].as_str()),
        (200, Some("missing")),
        "{body}"
    );

    let (status, answer) = blobs.upload(&start, data).await?;
    assert_eq!(
        (status, answer["state"].as_str()),
        (200, Some("complete")),
        "{answer}"
    );
    assert_eq!(blobs.get(&sha).await?, (200, data.to_vec()));
    assert_eq!(
        hub.count("SELECT count(*) FROM blobs WHERE removed_at_ms IS NULL AND job = 1")?,
        1
    );
    hub.shutdown().await
}

#[tokio::test]
async fn a_node_without_room_is_refused_and_the_board_says_so() -> TestResult {
    let hub = TestHub::start().await?;
    let mut node = hub.node("win-laptop", node_info(&[])).await?;
    hub.api.dispatch_ok("tester", "x").await?;
    let start = start_job(&mut node).await?;
    let board: Value = hub.api.get("/api/v1/board").await?;
    assert_eq!(board["storageWarnings"], json!([]));
    let stored = 64u64 * 1024 * 1024 * 1024 - 5;
    let fill = |job: &str| {
        format!(
            "INSERT INTO blobs (sha256, size, node, job, attempt, created_at_ms)
             VALUES ('{}', {stored}, 'win-laptop', {job}, NULL, 1)",
            "a".repeat(64)
        )
    };
    hub.write_db(&fill("NULL"))?;
    let blobs = Blobs::of(&hub, &node);
    let (status, answer) = blobs.upload(&start, b"too much").await?;
    assert_eq!((status, answer["code"].as_str()), (413, Some("too_large")));
    let board: Value = hub.api.get("/api/v1/board").await?;
    assert_eq!(
        board["storageWarnings"],
        json!([{"kind": "node_limit", "node": "win-laptop", "bytes": stored, "limit": stored + 5}])
    );
    // What was removed takes no room.
    hub.write_db("UPDATE blobs SET removed_at_ms = 5")?;
    let board: Value = hub.api.get("/api/v1/board").await?;
    assert_eq!(board["storageWarnings"], json!([]));
    let (status, _) = blobs.upload(&start, b"too much").await?;
    assert_eq!(status, 200);
    hub.shutdown().await
}

#[tokio::test]
async fn a_job_in_a_repository_reaches_the_node_with_its_workspace() -> TestResult {
    let hub = TestHub::start().await?;
    let mut info = node_info(&[]);
    info.repos = vec![RepoInfo {
        name: RepoName::new("app"),
    }];
    let mut node = hub.node("win-laptop", info).await?;
    for bad in [String::new(), "x".repeat(256)] {
        let workspace = json!({"kind": "git_worktree", "repo": "app", "ref": bad});
        let (status, body) = hub
            .api
            .dispatch("tester", "x", json!({"workspace": workspace}))
            .await?;
        assert_eq!(
            (status, body["code"].as_str()),
            (400, Some("invalid_request")),
            "{body}"
        );
    }
    for workspace in [
        json!({"kind": "git_worktree", "repo": "app", "ref": "feature/x"}),
        json!({"kind": "repository", "repo": "app"}),
    ] {
        let (status, body) = hub
            .api
            .dispatch("tester", "x", json!({"workspace": workspace}))
            .await?;
        assert_eq!(status, 201, "{body}");
        let start = start_job(&mut node).await?;
        assert_eq!(serde_json::to_value(&start.workspace)?, workspace);
        node.events(vec![colonyctl_protocol::node::KnownEvent::JobRejected(
            colonyctl_protocol::node::JobRejected {
                job: start.job,
                attempt: start.attempt,
                lease_epoch: start.lease_epoch,
                reason: colonyctl_protocol::node::RejectReason::InvalidRequest,
                detail: None,
                truncated: false,
            },
        )])
        .await?;
    }
    hub.shutdown().await
}
