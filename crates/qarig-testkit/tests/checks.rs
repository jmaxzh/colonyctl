//! Checks end to end: an agent reports results with evidence, the verdict follows from
//! them, and the evidence is readable on the hub's machine (ADR 0027).

use std::time::Duration;

use qarig_protocol::domain::Permissions;
use qarig_testkit::{
    JUDGE_AGENT, TEST_AGENT, TestCluster, TestResult, WAIT, eventually, fake_claude, fake_codex,
    hub_config, test_node, write_fake_claude_script, write_fake_codex_script,
};
use serde_json::{Value, json};

/// A PNG's first bytes.
const PNG: &str = "89504e470d0a1a0a00";

fn checks(ids: &[&str]) -> Value {
    ids.iter()
        .map(|id| json!({ "id": id, "title": format!("{id} holds") }))
        .collect()
}

async fn dispatch(cluster: &TestCluster, agent: &str, checks: Value) -> TestResult<u64> {
    dispatch_in(cluster, agent, checks, "task-1").await
}

async fn dispatch_in(
    cluster: &TestCluster,
    agent: &str,
    checks: Value,
    task: &str,
) -> TestResult<u64> {
    let extra = json!({ "task": task, "checks": checks });
    cluster
        .api()?
        .dispatch(agent, "Accept it.", &cluster.workspace(), extra)
        .await
}

async fn report(cluster: &TestCluster, job: u64) -> TestResult<Value> {
    cluster
        .api()?
        .get(&format!("/api/v1/jobs/{job}/report"))
        .await
}

/// The report once the hub has every file.
async fn complete_report(cluster: &TestCluster, job: u64) -> TestResult<Value> {
    eventually(WAIT, || async {
        let report = report(cluster, job).await.ok()?;
        let waiting = report["checks"]
            .as_array()
            .into_iter()
            .flatten()
            .flat_map(|c| c["evidence"].as_array().cloned().unwrap_or_default())
            .any(|e| e["state"] == "pending");
        (!waiting).then_some(report)
    })
    .await
}

fn report_call(id: &str, status: &str, more: Value) -> Value {
    let mut args = json!({ "id": id, "status": status, "observation": format!("saw {id}") });
    if let (Some(args), Some(more)) = (args.as_object_mut(), more.as_object()) {
        args.extend(more.clone());
    }
    json!({ "tool": "report_checks", "args": { "results": [args] } })
}

fn passed(id: &str) -> Value {
    report_call(id, "passed", json!({}))
}

/// What the agent's tool calls were answered with.
fn answers(cluster: &TestCluster) -> Vec<Value> {
    cluster
        .fake_codex_log()
        .into_iter()
        .filter(|entry| entry.get("tool").is_some())
        .map(|entry| entry["result"].clone())
        .collect()
}

#[tokio::test]
async fn results_and_evidence_reach_the_hub() -> TestResult {
    let cluster = TestCluster::start_with(&fake_codex!(), hub_config()?).await?;
    write_fake_codex_script(
        &cluster.codex_home(),
        json!([[
            { "write": "shots/登录 页.png", "hex": PNG },
            { "write": "client.log", "text": "一行日志\n" },
            { "write": "page.html", "text": "<script>alert(1)</script>" },
            passed("A1"),
            report_call("A2", "failed", json!({
                "baseline": "passed",
                "observation": "重新打开标签页后要求登录：\"请先登录\"\n第二行",
                "evidence": [
                    { "path": "shots/登录 页.png", "description": "登录页" },
                    { "path": "{cwd}/client.log", "description": "日志" },
                    { "path": "page.html", "description": "页面" }
                ]
            })),
            report_call("A3", "failed", json!({ "baseline": "failed" })),
            report_call("X1", "blocked", json!({ "title": "Found on the way" })),
            { "final": "done", "verdict": "passed" }
        ]]),
    )?;
    let job = dispatch(&cluster, JUDGE_AGENT, checks(&["A1", "A2", "A3"])).await?;
    let view = cluster.api()?.finished(job).await?;
    assert_eq!(view["outcome"], "completed", "{view}");
    // From the checks, not from what the agent said at the end.
    assert_eq!(view["verdict"], "failed");
    assert_eq!(
        view["untrusted"]["verdictSummary"],
        "1 of 4 passed, 1 failed, 1 failed before too, 1 blocked"
    );
    let counts = &view["checks"];
    assert_eq!(
        (
            &counts["total"],
            &counts["reported"],
            &counts["passed"],
            &counts["failed"],
            &counts["failedBefore"],
            &counts["blocked"]
        ),
        (
            &json!(4),
            &json!(4),
            &json!(1),
            &json!(1),
            &json!(1),
            &json!(1)
        )
    );

    let report = complete_report(&cluster, job).await?;
    let a2 = &report["checks"][1];
    assert_eq!(
        (&a2["id"], &a2["status"], &a2["baseline"]),
        (&json!("A2"), &json!("failed"), &json!("passed"))
    );
    assert_eq!(
        a2["untrustedObservation"],
        "重新打开标签页后要求登录：\"请先登录\"\n第二行"
    );
    assert_eq!(report["checks"][3]["added"], true);
    let evidence = a2["evidence"].as_array().cloned().unwrap_or_default();
    assert_eq!(evidence.len(), 3);
    assert_eq!(
        (&evidence[0]["name"], &evidence[0]["image"]),
        (&json!("登录 页.png"), &json!(true))
    );

    // The files are readable, and cannot do anything in a browser.
    let get = async |file: &Value| {
        let sha = file["sha256"].as_str().unwrap_or_default();
        reqwest::Client::new()
            .get(cluster.api()?.url(&format!("/api/v1/files/{sha}")))
            .bearer_auth(cluster.api_token()?)
            .send()
            .await
            .map_err(Into::<Box<dyn std::error::Error + Send + Sync>>::into)
    };
    for (file, kind) in evidence.iter().zip([
        "image/png",
        "text/plain; charset=utf-8",
        "text/plain; charset=utf-8",
    ]) {
        let answer = get(file).await?;
        assert_eq!(answer.status(), 200);
        assert_eq!(answer.headers()["content-type"], kind, "{file}");
        assert_eq!(answer.headers()["x-content-type-options"], "nosniff");
        assert_eq!(
            answer.headers()["content-security-policy"],
            "default-src 'none'; sandbox"
        );
    }
    let missing = get(&json!({ "sha256": "0".repeat(64) })).await?;
    assert_eq!(missing.status(), 404);
    // The prompt names the checks and the tool.
    let prompt = cluster
        .fake_codex_log()
        .iter()
        .find_map(|e| {
            (e["recv"]["method"] == "turn/start")
                .then(|| e["recv"]["params"]["input"][0]["text"].clone())
        })
        .unwrap_or_default();
    let prompt = prompt.as_str().unwrap_or_default();
    assert!(
        prompt.starts_with("Accept it.") && prompt.contains("- A2: A2 holds"),
        "{prompt}"
    );
    cluster.shutdown().await
}

/// Wrong reports are answered with what is wrong; an agent that leaves checks out is asked
/// once, and what is still missing then counts as not tested.
#[tokio::test]
async fn mistakes_are_answered_and_gaps_asked_for_once() -> TestResult {
    let cluster = TestCluster::start_with(&fake_codex!(), hub_config()?).await?;
    write_fake_codex_script(
        &cluster.codex_home(),
        json!([
            [
                report_call("A1", "failed", json!({ "baseline": "passed", "evidence": [{ "path": "nothing.png", "description": "x" }] })),
                report_call("A1", "failed", json!({})),
                report_call("A9", "passed", json!({})),
                report_call("A1", "done", json!({})),
                passed("A1"),
                { "final": "everything passed", "verdict": "passed" }
            ],
            [ passed("A2"), { "final": "reported", "verdict": "failed" } ],
            [ passed("A3"), { "final": "never asked for" } ]
        ]),
    )?;
    let job = dispatch(&cluster, JUDGE_AGENT, checks(&["A1", "A2", "A3"])).await?;
    let view = cluster.api()?.finished(job).await?;
    assert_eq!(view["outcome"], "completed");
    assert_eq!(view["verdict"], "blocked", "A3 has no result: {view}");
    // The turn that only adds results does not replace the agent's report.
    let message = view["untrusted"]["finalMessage"]
        .as_str()
        .unwrap_or_default();
    assert!(message.contains("everything passed"), "{message}");
    let answers = answers(&cluster);
    let texts: Vec<&str> = answers
        .iter()
        .filter_map(|a| a["content"][0]["text"].as_str())
        .collect();
    for (n, part) in [
        "does not exist",
        "`baseline`",
        "no check `A9`",
        "unknown variant",
    ]
    .iter()
    .enumerate()
    {
        assert!(
            answers[n]["isError"] == true && texts[n].contains(part),
            "{}",
            texts[n]
        );
    }
    assert_eq!(texts[4], "Recorded A1: passed.\nWithout a result: A2, A3.");
    let report = report(&cluster, job).await?;
    assert_eq!(report["checks"][1]["status"], "passed");
    assert_eq!(report["checks"][2]["status"], Value::Null);
    assert_eq!(report["counts"]["notTested"], 1);
    cluster.shutdown().await
}

/// Several results in one call: each is recorded on its own, and what is wrong with one is said
/// without losing the others.
#[tokio::test]
async fn results_are_reported_together() -> TestResult {
    let cluster = TestCluster::start_with(&fake_codex!(), hub_config()?).await?;
    let result = |id: &str, status: &str, more: Value| {
        report_call(id, status, more)["args"]["results"][0].clone()
    };
    let all = |results: Value| json!({ "tool": "report_checks", "args": { "results": results } });
    write_fake_codex_script(
        &cluster.codex_home(),
        json!([[
            all(json!([result("A1", "passed", json!({})), result("A2", "failed", json!({})), result("A3", "passed", json!({}))])),
            all(json!([])),
            all(json!([{ "status": "passed" }])),
            all(json!([result("A2", "failed", json!({ "baseline": "passed" }))])),
            { "final": "done" }
        ]]),
    )?;
    let job = dispatch(&cluster, TEST_AGENT, checks(&["A1", "A2", "A3"])).await?;
    assert_eq!(cluster.api()?.finished(job).await?["verdict"], "failed");
    let answers = answers(&cluster);
    let text = |n: usize| {
        answers[n]["content"][0]["text"]
            .as_str()
            .unwrap_or_default()
    };
    // What went wrong comes first; the call as a whole is no error.
    assert_eq!(answers[0]["isError"], false, "{}", text(0));
    let lines: Vec<&str> = text(0).lines().collect();
    assert!(
        lines[0].starts_with("A2: Not recorded:") && lines[0].contains("`baseline`"),
        "{}",
        lines[0]
    );
    assert_eq!(
        lines[1..],
        [
            "Recorded A1: passed.",
            "Recorded A3: passed.",
            "Without a result: A2."
        ]
    );
    for n in [1, 2] {
        assert_eq!(answers[n]["isError"], true, "{}", text(n));
    }
    assert!(
        text(3).ends_with("Every check has a result."),
        "{}",
        text(3)
    );
    let report = report(&cluster, job).await?;
    let statuses: Vec<&Value> = (0..3).map(|n| &report["checks"][n]["status"]).collect();
    assert_eq!(statuses, ["passed", "failed", "passed"]);
    cluster.shutdown().await
}

/// A changed result changes the verdict; the agent's own stays.
#[tokio::test]
async fn a_result_can_be_changed_with_a_reason() -> TestResult {
    let cluster = TestCluster::start_with(&fake_codex!(), hub_config()?).await?;
    write_fake_codex_script(
        &cluster.codex_home(),
        json!([[
            passed("A1"),
            report_call("A2", "failed", json!({ "baseline": "not_compared" })),
            { "final": "done" }
        ]]),
    )?;
    let job = dispatch(&cluster, TEST_AGENT, checks(&["A1", "A2"])).await?;
    assert_eq!(cluster.api()?.finished(job).await?["verdict"], "failed");
    let review = |check: &str, body: Value| {
        let path = format!("/api/v1/jobs/{job}/checks/{check}/review");
        let api = cluster.api();
        async move { api?.post(&path, &body).await }
    };
    let by = json!({ "kind": "claude-code", "sessionId": "s-1", "turnId": null });
    let (status, _) = review("A2", json!({ "status": "passed", "reason": " ", "by": by })).await?;
    assert_eq!(status, 400);
    let (status, _) = review("A7", json!({ "status": "passed", "reason": "x" })).await?;
    assert_eq!(status, 404);
    let (status, report) = review(
        "A2",
        json!({ "status": "passed", "reason": "the script blocked the request", "by": by }),
    )
    .await?;
    assert_eq!(status, 200, "{report}");
    assert_eq!(report["counts"]["verdict"], "passed");
    let a2 = &report["checks"][1];
    assert_eq!(
        (&a2["status"], &a2["review"]["status"], &a2["review"]["by"]),
        (
            &json!("failed"),
            &json!("passed"),
            &json!("claude-code:s-1")
        )
    );
    let view = cluster.api()?.job(job).await?;
    assert_eq!(
        (&view["verdict"], &view["checks"]["verdict"]),
        (&json!("failed"), &json!("passed"))
    );
    let task = cluster.api()?.get("/api/v1/tasks/task-1").await?;
    assert_eq!(task["counts"]["byVerdict"], json!({ "passed": 1 }));
    cluster.shutdown().await
}

/// The same id with another title is another check: a task's report keeps them apart.
#[tokio::test]
async fn a_task_report_has_every_round() -> TestResult {
    let cluster = TestCluster::start_with(&fake_codex!(), hub_config()?).await?;
    write_fake_codex_script(
        &cluster.codex_home(),
        json!([[passed("1"), { "final": "done" }]]),
    )?;
    let mut jobs = Vec::new();
    for title in ["It opens", "It closes"] {
        let job = dispatch_in(
            &cluster,
            TEST_AGENT,
            json!([{ "id": "1", "title": title }]),
            "mr-1",
        )
        .await?;
        cluster.api()?.finished(job).await?;
        jobs.push(job);
    }
    // A job without checks is not part of it.
    let plain = dispatch_in(&cluster, TEST_AGENT, json!([]), "mr-1").await?;
    assert_eq!(cluster.api()?.finished(plain).await?["checks"], Value::Null);
    let report = cluster.api()?.get("/api/v1/tasks/mr-1/report").await?;
    let found: Vec<(u64, &str)> = report["jobs"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|j| {
            (
                j["job"].as_u64().unwrap_or(0),
                j["checks"][0]["title"].as_str().unwrap_or_default(),
            )
        })
        .collect();
    assert_eq!(found, [(jobs[0], "It opens"), (jobs[1], "It closes")]);
    cluster.shutdown().await
}

/// A node killed in the middle of the job: what was reported before is there, with its
/// files, and the job gets no verdict.
#[tokio::test]
async fn results_survive_a_killed_node() -> TestResult {
    let cluster = TestCluster::start_hub_only(&fake_codex!(), hub_config()?).await?;
    write_fake_codex_script(
        &cluster.codex_home(),
        json!([[
            { "write": "a.png", "hex": PNG },
            report_call("A1", "passed", json!({ "evidence": [{ "path": "a.png", "description": "x" }] })),
            { "waitFile": "never" }
        ]]),
    )?;
    let mut node = cluster.spawn_node(&test_node!())?;
    cluster.node_online().await?;
    let job = dispatch(&cluster, TEST_AGENT, checks(&["A1", "A2"])).await?;
    // The hub is away when the result is reported: it only is in the node's database.
    cluster
        .api()?
        .job_until(job, |j| j["state"] == "running")
        .await?;
    eventually(WAIT, || async {
        (!answers(&cluster).is_empty()).then_some(())
    })
    .await?;
    node.kill()?;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let _node = cluster.spawn_node(&test_node!())?;
    let view = cluster.api()?.finished(job).await?;
    assert_eq!(
        (&view["outcome"], &view["verdict"]),
        (&json!("lost"), &Value::Null)
    );
    let report = complete_report(&cluster, job).await?;
    assert_eq!(report["checks"][0]["status"], "passed");
    assert_eq!(report["checks"][0]["evidence"][0]["state"], "available");
    assert_eq!(report["counts"]["verdict"], Value::Null);
    Ok(())
}

/// Claude Code reports through the same service.
#[tokio::test]
async fn claude_code_reports_too() -> TestResult {
    let cluster = TestCluster::start_with_claude(&fake_codex!(), &fake_claude!()).await?;
    write_fake_claude_script(
        &cluster.claude_config_dir(),
        json!([[passed("A1"), { "final": "done", "verdict": "passed" }], [passed("A2"), { "final": "also" }]]),
    )?;
    let job = dispatch(&cluster, qarig_testkit::CLAUDE_AGENT, checks(&["A1", "A2"])).await?;
    let view = cluster.api()?.finished(job).await?;
    assert_eq!(
        (&view["outcome"], &view["verdict"]),
        (&json!("completed"), &json!("passed")),
        "{view}"
    );
    cluster.shutdown().await
}

/// An agent that ends its turn without ever having had the tools did not test nothing: its job
/// could not report.
#[tokio::test]
async fn an_agent_without_the_tools_is_an_infrastructure_error() -> TestResult {
    let cluster = TestCluster::start_with_claude(&fake_codex!(), &fake_claude!()).await?;
    std::fs::create_dir_all(cluster.claude_config_dir())?;
    std::fs::write(
        cluster
            .claude_config_dir()
            .join(qarig_testkit::FAKE_CLAUDE_SCENARIO_FILE_NAME),
        json!({ "scenario": "script", "connect": false, "turns": [[{ "final": "all fine" }]] })
            .to_string(),
    )?;
    let job = dispatch(&cluster, qarig_testkit::CLAUDE_AGENT, checks(&["A1"])).await?;
    let view = cluster.api()?.finished(job).await?;
    assert_eq!(
        (&view["outcome"], &view["verdict"]),
        (&json!("infra_error"), &Value::Null),
        "{view}"
    );
    cluster.shutdown().await
}

/// A job may only show what it could read anyway.
#[tokio::test]
async fn evidence_from_elsewhere_needs_full_access() -> TestResult {
    let mut config = hub_config()?;
    if let Some(agent) = config.agents.values_mut().next() {
        agent.permissions = Permissions::WorkspaceWrite;
    }
    let cluster = TestCluster::start_with(&fake_codex!(), config).await?;
    let outside = cluster.workspace().join("..").join("outside.txt");
    std::fs::write(&outside, "x")?;
    let secret = cluster.node_data_dir().join("node-token");
    let show = |path: &std::path::Path| {
        report_call(
            "A1",
            "passed",
            json!({ "evidence": [{ "path": path, "description": "x" }] }),
        )
    };
    write_fake_codex_script(
        &cluster.codex_home(),
        json!([[show(&outside), show(&secret), passed("A1"), { "final": "done" }]]),
    )?;
    let job = dispatch(&cluster, TEST_AGENT, checks(&["A1"])).await?;
    cluster.api()?.finished(job).await?;
    let answers = answers(&cluster);
    let text = |n: usize| {
        answers[n]["content"][0]["text"]
            .as_str()
            .unwrap_or_default()
            .to_owned()
    };
    assert!(
        text(0).contains("must lie in the working directory"),
        "{}",
        text(0)
    );
    assert!(text(1).contains("configuration"), "{}", text(1));
    cluster.shutdown().await
}

/// What a dispatch may ask for.
#[tokio::test]
async fn bad_checks_are_refused() -> TestResult {
    let cluster = TestCluster::start_with(&fake_codex!(), hub_config()?).await?;
    for bad in [
        json!([{ "id": "A 1", "title": "x" }]),
        json!([{ "id": "A1", "title": "" }]),
        json!([{ "id": "A1", "title": "x" }, { "id": "A1", "title": "y" }]),
    ] {
        let (status, body) = cluster
            .api()?
            .post(
                "/api/v1/jobs",
                &json!({
                    "agent": TEST_AGENT, "prompt": "x", "checks": bad,
                    "dispatcher": { "kind": "other", "sessionId": null, "turnId": null },
                    "workspace": { "kind": "directory", "path": cluster.workspace() },
                }),
            )
            .await?;
        assert_eq!(status, 400, "{body}");
    }
    cluster.shutdown().await
}
