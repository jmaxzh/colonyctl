//! Talking to the agents of running jobs, end to end: questions, answers and messages
//! (ADR 0028).

use std::time::Duration;

use qarig_testkit::{
    CLAUDE_AGENT, TEST_AGENT, TestCluster, TestResult, WAIT, eventually, fake_claude, fake_codex,
    hub_config, write_fake_claude_script, write_fake_codex_script,
};
use serde_json::{Value, json};

async fn dispatch(cluster: &TestCluster, agent: &str, timeout_s: Option<u64>) -> TestResult<u64> {
    let checks = json!([{ "id": "A1", "title": "It opens" }, { "id": "A2", "title": "It closes" }]);
    let extra = json!({ "task": "mr-1", "timeoutS": timeout_s, "checks": checks });
    cluster
        .api()?
        .dispatch(agent, "Accept it.", &cluster.workspace(), extra)
        .await
}

fn passed(id: &str) -> Value {
    json!({ "tool": "report_checks", "args": { "results": [{ "id": id, "status": "passed", "observation": "seen" }] } })
}

fn ask() -> Value {
    json!({ "tool": "ask", "args": { "question": "Which account?", "tried": "the default one" } })
}

async fn send(cluster: &TestCluster, job: u64, body: Value) -> TestResult<(u16, Value)> {
    cluster
        .api()?
        .post(&format!("/api/v1/jobs/{job}/messages"), &body)
        .await
}

async fn wait(cluster: &TestCluster, job: u64, cursor: Value, timeout_s: u32) -> TestResult<Value> {
    let request = json!({ "jobs": [job], "attention": cursor, "timeoutS": timeout_s });
    Ok(cluster.api()?.post("/api/v1/wait", &request).await?.1)
}

/// Lets the agent end its turn (the file `go` in `dir`) a moment after the node got the message:
/// by then the agent has been given it, if it is given it at all before the turn is over.
async fn let_go_once_received(cluster: &TestCluster, dir: &std::path::Path) -> TestResult {
    let db = cluster.hub_db()?;
    eventually(WAIT, || async {
        db.query_row(
            "SELECT 1 FROM job_messages WHERE state = 'received'",
            [],
            |_| Ok(()),
        )
        .ok()
    })
    .await?;
    tokio::time::sleep(Duration::from_millis(500)).await;
    Ok(std::fs::write(dir.join("go"), "")?)
}

/// The job once its agent waits for an answer.
async fn asking(cluster: &TestCluster, job: u64) -> TestResult<Value> {
    cluster
        .api()?
        .job_until(job, |view| !view["question"].is_null())
        .await
}

fn prompts(log: &[Value]) -> Vec<String> {
    log.iter()
        .filter(|e| e["recv"]["type"] == "user" || e["recv"]["method"] == "turn/start")
        .map(|entry| {
            entry["recv"]["message"]["content"][0]["text"]
                .as_str()
                .or_else(|| entry["recv"]["params"]["input"][0]["text"].as_str())
                .unwrap_or_default()
                .to_owned()
        })
        .collect()
}

/// The agent asks, whoever waits is woken once, the answer reaches the agent, and the job goes
/// on. The time it waited does not count towards its timeout.
#[tokio::test]
async fn a_question_is_answered_and_the_job_goes_on() -> TestResult {
    let cluster = TestCluster::start(&fake_codex!()).await?;
    write_fake_codex_script(
        &cluster.codex_home(),
        json!([
            [ passed("A1"), ask(), ask(), { "final": "I asked" } ],
            [ passed("A2"), { "final": "all done" } ]
        ]),
    )?;
    let job = dispatch(&cluster, TEST_AGENT, Some(10)).await?;
    let view = asking(&cluster, job).await?;
    let question = &view["question"];
    assert_eq!(question["question"], 1);
    assert_eq!(question["untrustedText"], "Which account?");
    assert_eq!(question["untrustedTried"], "the default one");

    let woken = wait(&cluster, job, json!(0), 20).await?;
    assert_eq!(woken["pending"], json!([job]), "{woken}");
    assert_eq!(woken["attention"][0]["kind"], "question", "{woken}");
    assert_eq!(woken["attention"][0]["question"]["question"], 1);
    // The same question does not wake a second time, but is still shown.
    let again = wait(&cluster, job, woken["attentionCursor"].clone(), 11).await?;
    assert_eq!(again["timedOut"], true, "{again}");
    assert_eq!(again["attention"][0]["kind"], "question");
    // Who does not ask for it is not woken.
    let without = wait(&cluster, job, Value::Null, 1).await?;
    assert_eq!(
        (&without["timedOut"], &without["attention"]),
        (&json!(true), &json!([]))
    );

    let (status, body) = send(&cluster, job, json!({ "text": "hello" })).await?;
    assert_eq!(status, 409, "{body}");
    let (status, body) = send(&cluster, job, json!({ "text": "x", "question": 2 })).await?;
    assert_eq!(status, 409, "{body}");
    let answer = json!({ "text": "The test account", "question": 1, "clientRequestId": "k1" });
    let (status, sent) = send(&cluster, job, answer.clone()).await?;
    assert_eq!(
        (status, &sent["state"]),
        (200, &json!("delivered")),
        "{sent}"
    );
    // A repeated request is the same message.
    let (_, repeated) = send(&cluster, job, answer).await?;
    assert_eq!(repeated["id"], sent["id"]);

    let view = cluster.api()?.finished(job).await?;
    assert_eq!(
        (&view["outcome"], &view["verdict"], &view["question"]),
        (&json!("completed"), &json!("passed"), &Value::Null),
        "{view}"
    );
    assert_eq!(view["untrusted"]["finalMessage"], "all done");
    let prompts = prompts(&cluster.fake_codex_log());
    assert_eq!(prompts.len(), 2, "no reminder while it asked: {prompts:?}");
    assert!(prompts[1].contains("The test account"));
    let log = cluster.fake_codex_log();
    let second = log.iter().filter(|e| e["tool"] == "ask").nth(1);
    assert_eq!(second.map(|e| &e["result"]["isError"]), Some(&json!(true)));
    let steps = cluster.api()?.steps(job).await?;
    let shown = |s: &Value| s["untrusted"]["event"] == "message_received";
    assert!(steps.iter().any(shown), "{steps:?}");
    cluster.shutdown().await
}

/// Nobody answers: the job ends as blocked, without another turn.
#[tokio::test]
async fn a_question_nobody_answers_ends_the_job_as_blocked() -> TestResult {
    let mut config = hub_config()?;
    config.hub.question_wait_s = 1;
    let cluster = TestCluster::start_with(&fake_codex!(), config).await?;
    write_fake_codex_script(
        &cluster.codex_home(),
        json!([[ passed("A1"), ask(), { "final": "I asked" } ]]),
    )?;
    let job = dispatch(&cluster, TEST_AGENT, None).await?;
    let view = cluster.api()?.finished(job).await?;
    assert_eq!(
        (&view["outcome"], &view["verdict"]),
        (&json!("completed"), &json!("blocked")),
        "{view}"
    );
    let error = view["untrusted"]["error"].as_str().unwrap_or_default();
    assert!(error.contains("nobody answered"), "{view}");
    assert_eq!(prompts(&cluster.fake_codex_log()).len(), 1);
    cluster.shutdown().await
}

/// A job stopped while its agent waits was not completed, although the turn it asked in was.
#[tokio::test]
async fn a_job_stopped_while_it_asks_is_stopped() -> TestResult {
    let cluster = TestCluster::start(&fake_codex!()).await?;
    write_fake_codex_script(
        &cluster.codex_home(),
        json!([[ passed("A1"), ask(), { "final": "I asked" } ]]),
    )?;
    let job = dispatch(&cluster, TEST_AGENT, None).await?;
    asking(&cluster, job).await?;
    let path = format!("/api/v1/jobs/{job}/stop");
    cluster.api()?.post(&path, &json!({})).await?;
    let view = cluster.api()?.finished(job).await?;
    assert_eq!(
        (&view["outcome"], &view["verdict"]),
        (&json!("stopped"), &Value::Null),
        "{view}"
    );
    let (status, _) = send(&cluster, job, json!({ "text": "x", "question": 1 })).await?;
    assert_eq!(status, 409);
    cluster.shutdown().await
}

#[tokio::test]
async fn a_message_reaches_codex_while_it_works() -> TestResult {
    let cluster = TestCluster::start(&fake_codex!()).await?;
    write_fake_codex_script(
        &cluster.codex_home(),
        json!([[ passed("A1"), { "waitMessage": true }, passed("A2"), { "final": "done" } ]]),
    )?;
    let job = dispatch(&cluster, TEST_AGENT, None).await?;
    cluster
        .api()?
        .job_until(job, |view| view["checks"]["reported"] == 1)
        .await?;
    let (_, sent) = send(&cluster, job, json!({ "text": "Leave A3 out" })).await?;
    assert_eq!(sent["state"], "delivered", "{sent}");
    let view = cluster.api()?.finished(job).await?;
    assert_eq!(view["verdict"], "passed", "{view}");
    let log = cluster.fake_codex_log();
    let steers = |e: &&Value| e["recv"]["method"] == "turn/steer";
    assert_eq!(log.iter().filter(steers).count(), 1);
    cluster.shutdown().await
}

/// Claude Code says which messages it read.
#[tokio::test]
async fn a_message_reaches_claude_code_while_it_works() -> TestResult {
    let cluster = TestCluster::start_with_claude(&fake_codex!(), &fake_claude!()).await?;
    write_fake_claude_script(
        &cluster.claude_config_dir(),
        json!([[ passed("A1"), { "waitMessage": true }, passed("A2"), { "final": "done" } ]]),
    )?;
    let job = dispatch(&cluster, CLAUDE_AGENT, None).await?;
    cluster
        .api()?
        .job_until(job, |view| view["checks"]["reported"] == 1)
        .await?;
    let (_, sent) = send(&cluster, job, json!({ "text": "Leave A3 out" })).await?;
    assert_eq!(sent["state"], "delivered", "{sent}");
    let view = cluster.api()?.finished(job).await?;
    assert_eq!(view["verdict"], "passed", "{view}");
    cluster.shutdown().await
}

/// A message Claude Code only finds when its turn is over gets a turn of its own, and the job
/// ends with that.
#[tokio::test]
async fn a_late_message_to_claude_code_opens_another_turn() -> TestResult {
    let cluster = TestCluster::start_with_claude(&fake_codex!(), &fake_claude!()).await?;
    write_fake_claude_script(
        &cluster.claude_config_dir(),
        json!([
            [ passed("A1"), { "deafUntilFile": "go" }, { "final": "first" } ],
            [ passed("A2"), { "final": "second" } ]
        ]),
    )?;
    let job = dispatch(&cluster, CLAUDE_AGENT, None).await?;
    cluster
        .api()?
        .job_until(job, |view| view["checks"]["reported"] == 1)
        .await?;
    let config = cluster.claude_config_dir();
    let text = json!({ "text": "And A2" });
    let (sent, held) = tokio::join!(
        send(&cluster, job, text),
        let_go_once_received(&cluster, &config)
    );
    held?;
    let (_, sent) = sent?;
    assert_eq!(sent["state"], "delivered", "{sent}");
    let view = cluster.api()?.finished(job).await?;
    assert_eq!(
        (&view["verdict"], &view["untrusted"]["finalMessage"]),
        (&json!("passed"), &json!("second")),
        "{view}"
    );
    assert_eq!(prompts(&cluster.fake_claude_log()).len(), 2);
    let (status, _) = send(&cluster, job, json!({ "text": "too late" })).await?;
    assert_eq!(status, 409);
    cluster.shutdown().await
}

/// An answer that is faster than the end of the turn the agent asked in waits for it.
#[tokio::test]
async fn an_early_answer_waits_for_the_end_of_the_turn() -> TestResult {
    let cluster = TestCluster::start(&fake_codex!()).await?;
    write_fake_codex_script(
        &cluster.codex_home(),
        json!([
            [ passed("A1"), ask(), { "waitFile": "go" }, { "final": "I asked" } ],
            [ passed("A2"), { "final": "done" } ]
        ]),
    )?;
    let job = dispatch(&cluster, TEST_AGENT, None).await?;
    asking(&cluster, job).await?;
    let home = cluster.codex_home();
    let answer = json!({ "text": "This one", "question": 1 });
    let (sent, held) = tokio::join!(
        send(&cluster, job, answer),
        let_go_once_received(&cluster, &home)
    );
    held?;
    let (_, sent) = sent?;
    assert_eq!(sent["state"], "delivered", "{sent}");
    let view = cluster.api()?.finished(job).await?;
    assert_eq!(view["verdict"], "passed", "{view}");
    cluster.shutdown().await
}

/// Claude Code goes on in a copy of its session, which has an id of its own.
#[tokio::test]
async fn a_claude_code_job_goes_on_in_a_copy_of_its_session() -> TestResult {
    let cluster = TestCluster::start_with_claude(&fake_codex!(), &fake_claude!()).await?;
    let config = cluster.claude_config_dir();
    write_fake_claude_script(
        &config,
        json!([[ passed("A1"), passed("A2"), { "final": "one" } ]]),
    )?;
    let first = dispatch(&cluster, CLAUDE_AGENT, None).await?;
    let request = json!({ "prompt": "Again.", "dispatcher": { "kind": "other", "sessionId": null, "turnId": null } });
    let path = format!("/api/v1/jobs/{first}/continue");
    let (status, body) = cluster.api()?.post(&path, &request).await?;
    assert_eq!(status, 409, "not while it runs: {body}");
    let before = cluster.api()?.finished(first).await?;
    write_fake_claude_script(
        &config,
        json!([[ passed("A1"), passed("A2"), { "final": "two" } ]]),
    )?;
    let (status, body) = cluster.api()?.post(&path, &request).await?;
    assert_eq!(status, 201, "{body}");
    let job = body["job"].as_u64().ok_or("no job")?;
    let view = cluster.api()?.finished(job).await?;
    assert_eq!(
        (&view["verdict"], &view["untrusted"]["finalMessage"]),
        (&json!("passed"), &json!("two")),
        "{view}"
    );
    assert_eq!(view["tokens"], before["tokens"], "each job counts its own");
    let sessions: Vec<String> = cluster
        .hub_db()?
        .prepare("SELECT session_id FROM attempts ORDER BY job")?
        .query_map([], |r| r.get(0))?
        .collect::<Result<_, _>>()?;
    assert!(
        sessions.len() == 2 && sessions[0] != sessions[1],
        "{sessions:?}"
    );
    cluster.shutdown().await
}
