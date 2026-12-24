//! The HTTP API against a real hub on `127.0.0.1:0` (`docs/api.md`).

mod common;

use std::time::Duration;

use colonyctl_protocol::node::{HubFrame, JobAccepted, KnownEvent, NodeFrame};
use common::{TestHub, TestResult, node_info};
use futures_util::StreamExt;
use serde_json::json;

/// The health endpoint answers a challenge with the hub's proof that it holds the data
/// directory's API token, without any credential; without a challenge it answers as
/// before (api §2).
#[tokio::test]
async fn health_answers_a_challenge_with_the_hub_proof() -> TestResult {
    use colonyctl_protocol::api::{HubChallenge, HubProof};
    let hub = TestHub::start().await?;
    let client = &hub.api.client;
    let plain: serde_json::Value = client
        .get(hub.api.url("/api/v1/health"))
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(plain, json!({"status": "ok"}));

    let challenge = HubChallenge::random();
    let answer = client
        .get(
            hub.api
                .url(&format!("/api/v1/health?challenge={}", challenge.to_hex())),
        )
        .send()
        .await?;
    assert_eq!(answer.status(), 200);
    let body: serde_json::Value = answer.json().await?;
    assert_eq!(body["status"], "ok");
    let proof: HubProof = serde_json::from_value(body["proof"].clone())?;
    assert!(proof.verify(&hub.api.token, &challenge));
    assert!(!proof.verify(&hub.api.token, &HubChallenge::random()));

    for bad in ["", "abc", &"A".repeat(64), &"0".repeat(63)] {
        let answer = client
            .get(hub.api.url(&format!("/api/v1/health?challenge={bad}")))
            .send()
            .await?;
        assert_eq!(answer.status(), 400, "{bad:?}");
        let body: serde_json::Value = answer.json().await?;
        assert_eq!(body["code"], "invalid_request", "{bad:?}");
        assert_eq!(body["field"], "challenge", "{bad:?}");
    }
    hub.shutdown().await
}

#[tokio::test]
async fn requests_need_the_token_except_health() -> TestResult {
    let hub = TestHub::start().await?;
    let client = &hub.api.client;
    let health = client.get(hub.api.url("/api/v1/health")).send().await?;
    assert_eq!(health.status(), 200);
    let anonymous = client.get(hub.api.url("/api/v1/agents")).send().await?;
    assert_eq!(anonymous.status(), 401);
    let body: serde_json::Value = anonymous.json().await?;
    assert_eq!(body["code"], "unauthorized");
    let wrong = client
        .get(hub.api.url("/api/v1/agents"))
        .bearer_auth("0".repeat(64))
        .send()
        .await?;
    assert_eq!(wrong.status(), 401);
    let agents: Vec<serde_json::Value> = hub.api.get("/api/v1/agents").await?;
    let names: Vec<&str> = agents.iter().filter_map(|a| a["name"].as_str()).collect();
    assert_eq!(names, vec!["phone-tester", "tester"]);
    assert_eq!(agents[1]["definitionHash"].as_str().map(str::len), Some(64));
    let missing = client
        .get(hub.api.url("/api/v1/jobs/99"))
        .bearer_auth(&hub.api.token)
        .send()
        .await?;
    assert_eq!(missing.status(), 404);
    assert_eq!(
        missing.json::<serde_json::Value>().await?["code"],
        "not_found"
    );
    hub.shutdown().await
}

#[tokio::test]
async fn foreign_hosts_and_origins_are_refused() -> TestResult {
    let hub = TestHub::start().await?;
    let port = hub.hub.api_addr().port();
    let client = &hub.api.client;
    let rebinding = client
        .get(hub.api.url("/api/v1/agents"))
        .bearer_auth(&hub.api.token)
        .header("Host", format!("attacker.example:{port}"))
        .send()
        .await?;
    assert_eq!(rebinding.status(), 403);
    assert_eq!(
        rebinding.json::<serde_json::Value>().await?["code"],
        "forbidden"
    );
    let localhost = client
        .get(hub.api.url("/api/v1/agents"))
        .bearer_auth(&hub.api.token)
        .header("Host", format!("localhost:{port}"))
        .send()
        .await?;
    assert_eq!(localhost.status(), 200);
    let cross_site = client
        .get(hub.api.url("/api/v1/agents"))
        .bearer_auth(&hub.api.token)
        .header("Origin", "http://attacker.example")
        .send()
        .await?;
    assert_eq!(cross_site.status(), 403);
    let same_origin = client
        .get(hub.api.url("/api/v1/agents"))
        .bearer_auth(&hub.api.token)
        .header("Origin", format!("http://127.0.0.1:{port}"))
        .send()
        .await?;
    assert_eq!(same_origin.status(), 200);
    hub.shutdown().await
}

#[tokio::test]
async fn the_board_login_link_is_single_use_and_the_cookie_cannot_dispatch() -> TestResult {
    let hub = TestHub::start().await?;
    let port = hub.hub.api_addr().port();
    let client = &hub.api.client;
    let link = hub.hub.board_login_url()?;
    assert!(link.starts_with(&format!("http://127.0.0.1:{port}/board/login?code=")));
    let login = client.get(&link).send().await?;
    assert_eq!(login.status(), 303);
    assert_eq!(login.headers()["location"], "/");
    let cookie = login.headers()["set-cookie"].to_str()?.to_owned();
    assert!(
        cookie.contains("HttpOnly")
            && cookie.contains("SameSite=Strict")
            && cookie.contains("Path=/")
    );
    let pair = cookie.split(';').next().unwrap_or("").to_owned();
    assert_eq!(
        client.get(&link).send().await?.status(),
        401,
        "a code works once"
    );

    let jobs = client
        .get(hub.api.url("/api/v1/jobs"))
        .header("Cookie", &pair)
        .send()
        .await?;
    assert_eq!(jobs.status(), 200);
    let origin = format!("http://127.0.0.1:{port}");
    let dispatch = client
        .post(hub.api.url("/api/v1/jobs"))
        .header("Cookie", &pair)
        .header("Origin", &origin)
        .json(&json!({}))
        .send()
        .await?;
    assert_eq!(dispatch.status(), 403);
    let stop_without_origin = client
        .post(hub.api.url("/api/v1/jobs/1/stop"))
        .header("Cookie", &pair)
        .json(&json!({}))
        .send()
        .await?;
    assert_eq!(stop_without_origin.status(), 403);
    let stop = client
        .post(hub.api.url("/api/v1/jobs/1/stop"))
        .header("Cookie", &pair)
        .header("Origin", &origin)
        .json(&json!({}))
        .send()
        .await?;
    assert_eq!(stop.status(), 404, "authorised, but there is no job 1");
    // A used link says how to get a new one; the API token mints one, the cookie not.
    let used = client.get(&link).send().await?;
    assert!(used.text().await?.contains("colonyctl board"));
    for path in [
        "/api/v1/nodes",
        "/api/v1/nodes/win-laptop/drain",
        "/api/v1/nodes/win-laptop/resume",
        "/api/v1/nodes/win-laptop/forget",
    ] {
        let managed = client
            .post(hub.api.url(path))
            .header("Cookie", &pair)
            .header("Origin", &origin)
            .json(&json!({}))
            .send()
            .await?;
        assert_eq!(managed.status(), 403, "{path}: the cookie manages no nodes");
    }
    let minted = client
        .post(hub.api.url("/api/v1/board/login-links"))
        .header("Cookie", &pair)
        .header("Origin", &origin)
        .json(&json!({}))
        .send()
        .await?;
    assert_eq!(minted.status(), 403);
    let (status, fresh) = hub
        .api
        .post("/api/v1/board/login-links", &json!({}))
        .await?;
    assert_eq!(status, 200, "{fresh}");
    let fresh = fresh["url"].as_str().unwrap_or_default().to_owned();
    assert!(fresh.starts_with(&format!("http://127.0.0.1:{port}/board/login?code=")));
    assert_eq!(client.get(&fresh).send().await?.status(), 303);

    let bogus = client
        .get(hub.api.url("/api/v1/jobs"))
        .header("Cookie", "colonyctl_board=nope")
        .send()
        .await?;
    assert_eq!(bogus.status(), 401);

    let page = client.get(hub.api.url("/")).send().await?;
    assert_eq!(page.status(), 200);
    assert_eq!(
        page.headers()["content-security-policy"],
        "default-src 'self'; img-src 'self' data:; connect-src 'self'; frame-ancestors 'none'"
    );
    assert_eq!(page.headers()["x-frame-options"], "DENY");
    hub.shutdown().await
}

/// The routes that manage nodes exist and say that they do nothing yet.
#[tokio::test]
async fn managing_nodes_is_not_available_yet() -> TestResult {
    let hub = TestHub::start().await?;
    for path in [
        "/api/v1/nodes",
        "/api/v1/nodes/win-laptop/drain",
        "/api/v1/nodes/win-laptop/resume",
        "/api/v1/nodes/win-laptop/forget",
    ] {
        let (status, body) = hub.api.post(path, &json!({})).await?;
        assert_eq!(status, 400, "{path}: {body}");
        assert_eq!(body["code"], "invalid_request");
        let message = body["message"].as_str().unwrap_or_default();
        assert!(message.ends_with("is not available yet"), "{message}");
    }
    hub.shutdown().await
}

/// The errors axum produces itself come with an `ApiError` body too.
#[tokio::test]
async fn oversized_bodies_and_wrong_methods_get_api_errors() -> TestResult {
    let hub = TestHub::start().await?;
    let client = &hub.api.client;
    // A body the hub refuses by its declared length.
    let addr = hub.hub.api_addr();
    let stream = tokio::net::TcpStream::connect(addr).await?;
    let (mut read, mut write) = stream.into_split();
    let size = 5 * 1024 * 1024;
    let token = hub.api.token.clone();
    let sender = tokio::spawn(async move {
        use tokio::io::AsyncWriteExt;
        let head = format!(
            "POST /api/v1/jobs HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {token}\r\ncontent-type: application/json\r\ncontent-length: {size}\r\n\r\n"
        );
        // Just over the limit, then nothing more: no unread data makes the closing
        // connection reset before the answer is read.
        let _ = write.write_all(head.as_bytes()).await;
        let _ = write.write_all(&vec![b' '; 4 * 1024 * 1024 + 1024]).await;
        tokio::time::sleep(Duration::from_secs(10)).await;
        drop(write);
    });
    let mut answer = Vec::new();
    let _ = tokio::time::timeout(Duration::from_secs(10), async {
        use tokio::io::AsyncReadExt;
        let mut buf = [0u8; 4096];
        while let Ok(n) = read.read(&mut buf).await {
            if n == 0 {
                break;
            }
            answer.extend_from_slice(&buf[..n]);
            if String::from_utf8_lossy(&answer).contains("}") {
                break;
            }
        }
    })
    .await;
    sender.abort();
    let answer = String::from_utf8_lossy(&answer).into_owned();
    assert!(answer.starts_with("HTTP/1.1 413"), "{answer}");
    assert!(answer.contains("\"payload_too_large\""), "{answer}");
    let wrong = client
        .get(hub.api.url("/api/v1/wait"))
        .bearer_auth(&hub.api.token)
        .send()
        .await?;
    assert_eq!(wrong.status(), 405);
    let body: serde_json::Value = wrong.json().await?;
    assert_eq!(body["code"], "invalid_request", "{body}");
    hub.shutdown().await
}

#[tokio::test]
async fn dispatch_is_idempotent_by_client_request_id() -> TestResult {
    let hub = TestHub::start().await?;
    let node = hub.node("win-laptop", node_info(&[])).await?;
    node.close().await?;
    let request = json!({
        "clientRequestId": "6f1e8c55-1b1d-4b39-9a54-1f0f8e0e2d11",
        "dispatcher": {"kind": "codex", "sessionId": "thread-1", "turnId": "turn-1"},
    });
    let (status, first) = hub
        .api
        .dispatch("tester", "Test the login.\nMore.", request.clone())
        .await?;
    assert_eq!(status, 201, "{first}");
    assert_eq!(first["deduplicated"], false);
    assert_eq!(first["task"], "codex:thread-1");
    assert_eq!(first["state"], "queued");

    // The same request in a later turn of the same session: the first job.
    let mut later_turn = request.clone();
    later_turn["dispatcher"]["turnId"] = json!("turn-2");
    let (status, again) = hub
        .api
        .dispatch("tester", "Test the login.\nMore.", later_turn)
        .await?;
    assert_eq!(status, 200);
    assert_eq!(again["job"], first["job"]);
    assert_eq!(again["deduplicated"], true);

    // The same key with another prompt, or from another session: a conflict.
    let (status, conflict) = hub
        .api
        .dispatch("tester", "Something else.", request.clone())
        .await?;
    assert_eq!(status, 409);
    assert_eq!(conflict["code"], "conflict");
    assert_eq!(conflict["job"], first["job"]);
    let mut other_session = request;
    other_session["dispatcher"]["sessionId"] = json!("thread-2");
    let (status, _) = hub
        .api
        .dispatch("tester", "Test the login.\nMore.", other_session)
        .await?;
    assert_eq!(status, 409);

    let job = hub.api.job(first["job"].as_u64().unwrap_or(0)).await?;
    assert_eq!(job["title"], "Test the login.");
    assert_eq!(hub.count("SELECT count(*) FROM jobs")?, 1);
    hub.shutdown().await
}

#[tokio::test]
async fn dispatch_errors() -> TestResult {
    let hub = TestHub::start().await?;
    // No node is known at all: nothing can run.
    let (status, body) = hub.api.dispatch("tester", "x", json!({})).await?;
    assert_eq!(status, 422);
    assert_eq!(body["code"], "unsatisfiable_requirements");

    let node = hub.node("win-laptop", node_info(&[])).await?;
    node.close().await?;
    let (status, body) = hub.api.dispatch("phone-tester", "x", json!({})).await?;
    assert_eq!(status, 422, "{body}");
    let missing = body["missing"].as_array().cloned().unwrap_or_default();
    assert_eq!(missing.len(), 1);
    assert_eq!(missing[0]["requirement"], "resource");
    assert_eq!(missing[0]["value"], "phone");
    assert_eq!(missing[0]["nodesWithIt"], json!([]));

    let (status, body) = hub
        .api
        .dispatch(
            "tester",
            "x",
            json!({"workspace": {"kind": "directory", "path": "/elsewhere"}}),
        )
        .await?;
    assert_eq!(status, 422);
    assert_eq!(body["missing"][0]["requirement"], "workspace");

    // A field the hub cannot honour yet is refused, never ignored.
    for (overrides, field) in [
        (json!({"node": "win-laptop"}), "node"),
        (
            json!({"workspace": {"kind": "git_worktree", "repo": "app"}}),
            "workspace",
        ),
        (
            json!({"workspace": {"kind": "repository", "repo": "app"}}),
            "workspace",
        ),
    ] {
        let (status, body) = hub.api.dispatch("tester", "x", overrides).await?;
        assert_eq!(status, 400, "{body}");
        assert_eq!(body["code"], "invalid_request");
        assert_eq!(body["field"], field);
    }

    let (status, body) = hub.api.dispatch("nobody", "x", json!({})).await?;
    assert_eq!(status, 404);
    assert_eq!(body["code"], "unknown_agent");
    assert_eq!(body["known"], json!(["phone-tester", "tester"]));

    let (status, body) = hub
        .api
        .dispatch("tester", "x", json!({"requirements": {}}))
        .await?;
    assert_eq!(status, 400);
    assert_eq!(body["code"], "invalid_request");
    assert_eq!(body["field"], "requirements");

    let (status, body) = hub
        .api
        .dispatch("tester", &"x".repeat(512 * 1024 + 1), json!({}))
        .await?;
    assert_eq!(status, 413);
    assert_eq!(body["code"], "payload_too_large");
    hub.shutdown().await
}

#[tokio::test]
async fn unfinished_job_limits() -> TestResult {
    let config = format!(
        "{}\n[hub]\nmax_unfinished_jobs = 3\nmax_unfinished_jobs_per_task = 2\n",
        common::DEFAULT_CONFIG
    );
    let hub = TestHub::start_with(&config).await?;
    hub.node("win-laptop", node_info(&[]))
        .await?
        .close()
        .await?;
    let in_task = json!({"task": "t1"});
    for _ in 0..2 {
        let (status, _) = hub.api.dispatch("tester", "x", in_task.clone()).await?;
        assert_eq!(status, 201);
    }
    let (status, body) = hub.api.dispatch("tester", "x", in_task).await?;
    assert_eq!(status, 429);
    assert_eq!(body["code"], "task_job_limit");
    assert_eq!(body["limit"], 2);
    let (status, _) = hub
        .api
        .dispatch("tester", "x", json!({"task": "t2"}))
        .await?;
    assert_eq!(status, 201);
    let (status, body) = hub
        .api
        .dispatch("tester", "x", json!({"task": "t3"}))
        .await?;
    assert_eq!(status, 429);
    assert_eq!(body["code"], "job_limit");
    hub.shutdown().await
}

#[tokio::test]
async fn wait_any_all_and_timeout() -> TestResult {
    let hub = TestHub::start().await?;
    hub.node("win-laptop", node_info(&[]))
        .await?
        .close()
        .await?;
    let a = hub.api.dispatch_ok("tester", "a").await?;
    let b = hub.api.dispatch_ok("tester", "b").await?;

    let (status, body) = hub
        .api
        .post(
            "/api/v1/wait",
            &json!({"jobs": [a, b], "mode": "any", "timeoutS": 1}),
        )
        .await?;
    assert_eq!(status, 200);
    assert_eq!(body["timedOut"], true);
    assert_eq!(body["pending"], json!([a, b]));
    assert_eq!(body["retryAfterS"], 1);

    // A waiter is woken when a job finishes.
    let api = hub.api.clone();
    let waiter = tokio::spawn(async move {
        api.post(
            "/api/v1/wait",
            &json!({"jobs": [a, b], "mode": "any", "timeoutS": 30}),
        )
        .await
    });
    tokio::time::sleep(Duration::from_millis(200)).await;
    let (status, cancelled) = hub
        .api
        .post(&format!("/api/v1/jobs/{a}/cancel"), &json!({}))
        .await?;
    assert_eq!(status, 200);
    assert_eq!(cancelled["changed"], true);
    let (status, body) = waiter.await??;
    assert_eq!(status, 200);
    assert_eq!(body["timedOut"], false);
    assert_eq!(body["finished"][0]["id"], a);
    assert_eq!(body["finished"][0]["outcome"], "stopped");
    assert_eq!(body["pending"], json!([b]));

    // `task` waits for the jobs unfinished when the request arrives.
    let task = hub.api.job(b).await?["task"].clone();
    let (_, body) = hub
        .api
        .post(
            "/api/v1/wait",
            &json!({"task": task, "mode": "all", "timeoutS": 1}),
        )
        .await?;
    assert_eq!(body["pending"], json!([b]));
    hub.api
        .post(&format!("/api/v1/jobs/{b}/stop"), &json!({}))
        .await?;
    let (_, body) = hub
        .api
        .post(
            "/api/v1/wait",
            &json!({"task": task, "mode": "all", "timeoutS": 1}),
        )
        .await?;
    assert_eq!(
        body,
        json!({"finished": [], "pending": [], "timedOut": false, "retryAfterS": null})
    );

    let (status, body) = hub
        .api
        .post("/api/v1/wait", &json!({"jobs": [a], "timeoutS": 281}))
        .await?;
    assert_eq!(status, 400);
    assert_eq!(body["field"], "timeoutS");
    let (status, _) = hub
        .api
        .post("/api/v1/wait", &json!({"timeoutS": 5}))
        .await?;
    assert_eq!(status, 400);
    let (status, body) = hub
        .api
        .post("/api/v1/wait", &json!({"jobs": [999], "timeoutS": 5}))
        .await?;
    assert_eq!(status, 404);
    assert_eq!(body["code"], "not_found");
    hub.shutdown().await
}

#[tokio::test]
async fn stop_and_cancel() -> TestResult {
    let hub = TestHub::start().await?;
    let mut node = hub.node("win-laptop", node_info(&[])).await?;
    let running = hub.api.dispatch_ok("tester", "first").await?;
    let queued = hub.api.dispatch_ok("tester", "second").await?;
    let HubFrame::StartJob(start) = node.command().await? else {
        return Err("expected start_job".into());
    };
    assert_eq!(start.job.get(), running);
    node.events(vec![KnownEvent::JobAccepted(JobAccepted {
        job: start.job,
        attempt: start.attempt,
        lease_epoch: start.lease_epoch,
    })])
    .await?;

    // Cancel applies to queued jobs only.
    let (status, body) = hub
        .api
        .post(&format!("/api/v1/jobs/{running}/cancel"), &json!({}))
        .await?;
    assert_eq!(status, 409);
    assert_eq!(body["code"], "conflict");
    let (status, body) = hub
        .api
        .post(&format!("/api/v1/jobs/{queued}/cancel"), &json!({"reason": "not needed", "by": {"kind": "cli", "sessionId": null, "turnId": null}}))
        .await?;
    assert_eq!(status, 200);
    assert_eq!(body["changed"], true);
    assert_eq!(body["job"]["state"], "finished");
    assert_eq!(body["job"]["outcome"], "stopped");
    assert_eq!(body["job"]["stop"]["requestedBy"], "cli");
    let (_, again) = hub
        .api
        .post(&format!("/api/v1/jobs/{queued}/cancel"), &json!({}))
        .await?;
    assert_eq!(again["changed"], false);

    // Stop asks the node; the job is stopping until the node reports the end.
    let (status, body) = hub
        .api
        .post(
            &format!("/api/v1/jobs/{running}/stop"),
            &json!({"by": {"kind": "claude-code", "sessionId": "s1", "turnId": null}}),
        )
        .await?;
    assert_eq!(status, 200);
    assert_eq!(body["changed"], true);
    assert_eq!(body["job"]["state"], "stopping");
    assert_eq!(body["job"]["stop"]["requestedBy"], "claude-code:s1");
    let HubFrame::StopJob(stop) = node.command().await? else {
        return Err("expected stop_job".into());
    };
    assert_eq!(stop.lease_epoch, start.lease_epoch);
    let (_, again) = hub
        .api
        .post(&format!("/api/v1/jobs/{running}/stop"), &json!({}))
        .await?;
    assert_eq!(again["changed"], false);
    let (status, _) = hub.api.post("/api/v1/jobs/99/stop", &json!({})).await?;
    assert_eq!(status, 404);
    node.send(&NodeFrame::Heartbeat(colonyctl_protocol::node::Heartbeat {
        node_time: colonyctl_protocol::Timestamp::now(),
        boot_id: node.spec.boot.clone(),
        running: vec![],
        resources: vec![],
        free_disk_bytes: None,
        rate_limits: vec![],
        outbox: Default::default(),
        draining: false,
    }))
    .await?;
    // Accepted, then the node no longer reports it without job_finished: lost.
    let job = hub
        .api
        .job_until(running, |j| j["state"] == "finished")
        .await?;
    assert_eq!(job["outcome"], "lost");
    hub.shutdown().await
}

#[tokio::test]
async fn lists_and_pages() -> TestResult {
    let hub = TestHub::start().await?;
    hub.node("win-laptop", node_info(&[]))
        .await?
        .close()
        .await?;
    for i in 0..3 {
        hub.api
            .dispatch(
                "tester",
                &format!("job {i}"),
                json!({"task": format!("task-{i}"), "taskTitle": "T"}),
            )
            .await?;
    }
    let page: serde_json::Value = hub.api.get("/api/v1/jobs?limit=2").await?;
    assert_eq!(page["jobs"].as_array().map(Vec::len), Some(2));
    assert_eq!(page["jobs"][0]["id"], 3);
    assert_eq!(page["nextBefore"], 2);
    let rest: serde_json::Value = hub.api.get("/api/v1/jobs?limit=2&before=2").await?;
    assert_eq!(rest["jobs"].as_array().map(Vec::len), Some(1));
    assert_eq!(rest["nextBefore"], serde_json::Value::Null);
    let filtered: serde_json::Value = hub.api.get("/api/v1/jobs?task=task-1&state=queued").await?;
    assert_eq!(filtered["jobs"][0]["id"], 2);
    let bad = hub
        .api
        .get::<serde_json::Value>("/api/v1/jobs?limit=501")
        .await;
    assert!(bad.is_err());

    let tasks: serde_json::Value = hub.api.get("/api/v1/tasks?limit=2").await?;
    assert_eq!(tasks["tasks"].as_array().map(Vec::len), Some(2));
    let cursor = tasks["nextBefore"].as_str().unwrap_or_default().to_owned();
    let more: serde_json::Value = hub
        .api
        .get(&format!("/api/v1/tasks?limit=2&before={cursor}"))
        .await?;
    assert_eq!(more["tasks"].as_array().map(Vec::len), Some(1));
    let task: serde_json::Value = hub.api.get("/api/v1/tasks/task-0").await?;
    assert_eq!(task["title"], "T");
    assert_eq!(task["counts"]["queued"], 1);
    let steps: serde_json::Value = hub
        .api
        .get("/api/v1/jobs/1/steps?kinds=message,error&tail=5")
        .await?;
    assert_eq!(steps["steps"], json!([]));
    let nodes: Vec<serde_json::Value> = hub.api.get("/api/v1/nodes").await?;
    assert_eq!(nodes[0]["name"], "win-laptop");
    assert_eq!(nodes[0]["online"], false);
    let board: serde_json::Value = hub.api.get("/api/v1/board").await?;
    assert_eq!(board["counts"]["queued"], 3);
    assert_eq!(board["tasks"].as_array().map(Vec::len), Some(3));
    hub.shutdown().await
}

#[tokio::test]
async fn the_event_stream_starts_with_a_snapshot_and_follows_changes() -> TestResult {
    let hub = TestHub::start().await?;
    hub.node("win-laptop", node_info(&[]))
        .await?
        .close()
        .await?;
    let response = hub
        .api
        .client
        .get(hub.api.url("/api/v1/events"))
        .bearer_auth(&hub.api.token)
        .send()
        .await?;
    assert_eq!(response.status(), 200);
    assert!(
        response.headers()["content-type"]
            .to_str()?
            .starts_with("text/event-stream")
    );
    let mut body = response.bytes_stream();
    let mut text = String::new();
    let mut dispatched = false;
    let deadline = tokio::time::Instant::now() + common::WAIT;
    while !(text.contains("event: job") && text.contains("event: counts")) {
        let chunk = tokio::time::timeout_at(deadline, body.next())
            .await
            .map_err(|_| format!("no job event in: {text}"))?
            .ok_or("stream ended")??;
        text.push_str(&String::from_utf8_lossy(&chunk));
        if !dispatched && text.contains("event: snapshot") {
            dispatched = true;
            hub.api.dispatch_ok("tester", "watch me").await?;
        }
    }
    let first = text.split("\n\n").next().unwrap_or("");
    assert!(first.contains("event: snapshot"), "{first}");
    assert!(first.contains("id: "), "{first}");
    assert!(text.contains("event: task"));
    hub.shutdown().await
}

#[tokio::test]
async fn one_hub_per_data_directory_and_the_token_survives_restarts() -> TestResult {
    let hub = TestHub::start().await?;
    let config = colonyctl_protocol::config::HubConfig::from_toml_str(common::DEFAULT_CONFIG)?;
    let mut options = colonyctl_hub::HubOptions::new(hub.data_dir(), config);
    options.api_addr = "127.0.0.1:0".parse()?;
    options.node_addr = "127.0.0.1:0".parse()?;
    let second = colonyctl_hub::Hub::start(options).await;
    assert!(
        matches!(
            second,
            Err(colonyctl_hub::HubError::Platform(
                colonyctl_platform::PlatformError::Locked { .. }
            ))
        ),
        "{second:?}"
    );
    let token = hub.api.token.clone();
    hub.node("win-laptop", node_info(&[]))
        .await?
        .close()
        .await?;
    let job = hub.api.dispatch_ok("tester", "survive a restart").await?;
    let TestHub {
        hub: handle, dir, ..
    } = hub;
    handle.shutdown().await?;
    let again = TestHub::start_in(dir, common::DEFAULT_CONFIG).await?;
    assert_eq!(again.api.token, token);
    assert_eq!(again.api.job(job).await?["state"], "queued");
    let bad =
        TestHub::start_with("[agents.x]\nruntime = \"codex\"\ninstructions = \"missing.md\"\n")
            .await;
    assert!(matches!(bad, Err(e) if e.to_string().contains("missing.md")));
    again.shutdown().await
}
