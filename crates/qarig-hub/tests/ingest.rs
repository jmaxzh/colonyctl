//! How the hub stores what node protocol 1.1 adds (`docs/protocol.md` §8.3, §8.4;
//! `docs/data-model.md`): `session_info`, `usage_summary`, `otel` records, quota snapshots,
//! rate-limit status, usage roles, `JobView.usage` and the account HMAC key in `welcome`.

mod common;

use common::{DEFAULT_CONFIG, FakeNode, NodeSpec, TestHub, TestResult, node_info};
use qarig_protocol::Sha256Digest;
use qarig_protocol::Timestamp;
use qarig_protocol::domain::{Outcome, RuntimeId};
use qarig_protocol::ids::{AttemptNo, LeaseEpoch, SessionId};
use qarig_protocol::node::auth::AccountHmac;
use qarig_protocol::node::{
    ExitInfo, HubFrame, JobAccepted, JobFinished, JobStarted, KnownEvent, OtelEvent, OtelRecord,
    OtelSignal, ProcessEnd, ProcessIdentity, ProtocolVersion, RateLimitEvent, RuntimeInfo,
    SessionInfoEvent, StartJob, StepEvent, UsageEvent, UsageSummaryEvent,
};
use qarig_protocol::steps::{Step, StepPayload};
use qarig_protocol::usage::{
    BillingMode, CreditsSnapshot, RateLimitSnapshot, RateLimitStatus, TokenCounts, UsageRecord,
    UsageSource,
};
use serde_json::json;

/// The default agents plus one that runs Claude Code.
fn config() -> String {
    format!(
        "{DEFAULT_CONFIG}\n[agents.claude]\nruntime = \"claude-code\"\npermissions = \"workspace-write\"\n"
    )
}

/// A fake node that offers Codex and Claude Code.
async fn node(hub: &TestHub) -> TestResult<FakeNode> {
    let mut info = node_info(&[]);
    info.allowed_runtimes.push(RuntimeId::ClaudeCode);
    info.runtimes.push(RuntimeInfo {
        runtime: RuntimeId::ClaudeCode,
        installed: true,
        version: Some("2.3.4".into()),
        logged_in: Some(true),
        billing_mode: None,
        warnings: vec![],
        capabilities: None,
        models: vec![],
        automatic_model: None,
    });
    hub.node("win-laptop", info).await
}

/// The next `start_job`, skipping `collect` for earlier attempts.
async fn start_job(node: &mut FakeNode) -> TestResult<StartJob> {
    loop {
        match node.command().await? {
            HubFrame::StartJob(start) => return Ok(start),
            HubFrame::Collect(_) => {}
            other => return Err(format!("expected start_job, got {other:?}").into()),
        }
    }
}

/// Dispatches `agent`, takes the attempt and reports it running with `session`.
async fn running(
    hub: &TestHub,
    node: &mut FakeNode,
    agent: &str,
    session: Option<&str>,
) -> TestResult<StartJob> {
    hub.api.dispatch_ok(agent, "x").await?;
    let start = start_job(node).await?;
    node.events(vec![
        KnownEvent::JobAccepted(JobAccepted {
            job: start.job,
            attempt: start.attempt,
            lease_epoch: start.lease_epoch,
        }),
        started(&start, session),
    ])
    .await?;
    Ok(start)
}

fn started(start: &StartJob, session: Option<&str>) -> KnownEvent {
    KnownEvent::JobStarted(JobStarted {
        job: start.job,
        attempt: start.attempt,
        lease_epoch: start.lease_epoch,
        session_id: session.map(SessionId::new),
        process: ProcessIdentity {
            pid: 4242,
            start_time: 7,
        },
        runtime_version: Some("2.3.4".into()),
        working_directory: "/work/repo".into(),
        transcript_path: None,
        model: Some("model-a".into()),
        quota_start: Some(vec![snapshot(Some(RateLimitStatus::Allowed))]),
        commit: None,
    })
}

fn finished(start: &StartJob) -> KnownEvent {
    KnownEvent::JobFinished(JobFinished {
        job: start.job,
        attempt: start.attempt,
        lease_epoch: start.lease_epoch,
        outcome: Outcome::Completed,
        verdict: None,
        exit: Some(ExitInfo {
            code: Some(0),
            signal: None,
            end: ProcessEnd::Exited,
        }),
        stop_requested: false,
        duration_ms: Some(1500),
        error: None,
        tree_gone: true,
        truncated: false,
        quota_end: Some(vec![snapshot(Some(RateLimitStatus::Rejected))]),
        checks: vec![],
    })
}

fn snapshot(status: Option<RateLimitStatus>) -> RateLimitSnapshot {
    RateLimitSnapshot {
        runtime: RuntimeId::ClaudeCode,
        limit_id: "five_hour".into(),
        plan: None,
        window_minutes: Some(300),
        used: None,
        limit: None,
        used_percent: Some(40.0),
        resets_at: None,
        observed_at: Timestamp::now(),
        status,
        credits: None,
        spend_limit_reached: None,
        main: None,
    }
}

fn session_info(start: &StartJob) -> SessionInfoEvent {
    SessionInfoEvent {
        job: start.job,
        attempt: start.attempt,
        lease_epoch: start.lease_epoch,
        session_id: None,
        cli_version: None,
        model: None,
        billing_mode: None,
        account_hmac: None,
        env_fingerprint: None,
        env_fingerprint_json: None,
        active_mcp: None,
        truncated: false,
    }
}

fn usage(start: &StartJob, source: UsageSource, request_id: &str, derived: bool) -> KnownEvent {
    KnownEvent::Usage(UsageEvent {
        job: start.job,
        attempt: start.attempt,
        lease_epoch: start.lease_epoch,
        record: UsageRecord {
            source,
            request_id: request_id.into(),
            session_id: None,
            turn_id: None,
            at: None,
            model_requested: None,
            model_served: None,
            tokens: TokenCounts {
                input_uncached: 10,
                cache_read: 5,
                cache_write: 0,
                output: 7,
                reasoning: None,
            },
            raw_usage_json: json!({}),
            request_id_derived: derived,
        },
    })
}

/// The events the hub stored for `kind`, as `(applied, error)`.
fn stored(hub: &TestHub, kind: &str) -> TestResult<Vec<(i64, Option<String>)>> {
    let db = hub.db()?;
    let mut stmt =
        db.prepare("SELECT applied, error FROM node_events WHERE kind = ?1 ORDER BY seq")?;
    let rows = stmt
        .query_map([kind], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<Result<_, _>>()?;
    Ok(rows)
}

#[tokio::test]
async fn session_info_fills_the_session_and_the_attempt() -> TestResult {
    let hub = TestHub::start_with(&config()).await?;
    let mut node = node(&hub).await?;
    let start = running(&hub, &mut node, "claude", Some("sess-1")).await?;
    let fingerprint = Sha256Digest::of(b"environment");
    let hmac = AccountHmac::from_bytes([9; 32]);
    let mut first = session_info(&start);
    first.cli_version = Some("2.3.5".into());
    first.model = Some("model-b".into());
    first.billing_mode = Some(BillingMode::Subscription);
    first.account_hmac = Some(hmac);
    first.env_fingerprint = Some(fingerprint);
    first.env_fingerprint_json = json!({"cliVersion": "2.3.5"}).as_object().cloned();
    node.events(vec![KnownEvent::SessionInfo(first)]).await?;
    let row = |hub: &TestHub| -> TestResult<(String, String, Option<String>, Option<String>)> {
        Ok(hub.db()?.query_row(
            "SELECT cli_version, model, billing_mode, account_hmac FROM sessions WHERE session_id = 'sess-1'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )?)
    };
    assert_eq!(
        row(&hub)?,
        (
            "2.3.5".into(),
            "model-b".into(),
            Some("subscription".into()),
            Some(hmac.to_hex())
        )
    );
    let (env, env_json): (String, String) = hub.db()?.query_row(
        "SELECT env_fingerprint, env_fingerprint_json FROM attempts WHERE job = ?1",
        [start.job.get() as i64],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    assert_eq!(env, fingerprint.to_hex());
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&env_json)?,
        json!({"cliVersion": "2.3.5"})
    );

    // Later non-null fields win; null fields and a billing mode of a later version change
    // nothing.
    let mut later = serde_json::to_value(KnownEvent::SessionInfo(SessionInfoEvent {
        model: Some("model-c".into()),
        ..session_info(&start)
    }))?;
    later["billingMode"] = json!("enterprise_pool");
    let seq = node.next_seq;
    node.next_seq += 1;
    node.send_raw_events(vec![(seq, later)]).await?;
    assert_eq!(
        row(&hub)?,
        (
            "2.3.5".into(),
            "model-c".into(),
            Some("subscription".into()),
            Some(hmac.to_hex())
        )
    );
    assert_eq!(stored(&hub, "session_info")?, vec![(1, None), (1, None)]);
    hub.shutdown().await
}

/// Text from a node is bounded, and `commit` is a git object id or nothing: people paste it
/// into commands.
#[tokio::test]
async fn the_working_directory_is_cut_and_the_commit_checked() -> TestResult {
    let sha1 = "0123456789abcdef0123456789abcdef01234567".to_owned();
    for (commit, stored) in [
        (sha1.clone(), Some(sha1.clone())),
        ("a".repeat(64), Some("a".repeat(64))),
        ("0123456".into(), None),
        (format!("{}$(x)", &sha1[..36]), None),
        (format!("{sha1}\n"), None),
    ] {
        let hub = TestHub::start_with(&config()).await?;
        let mut node = node(&hub).await?;
        let start = accepted(&hub, &mut node, "claude").await?;
        let mut event = started(&start, Some("sess"));
        if let KnownEvent::JobStarted(e) = &mut event {
            e.working_directory = "é".repeat(5000);
            e.commit = Some(commit.clone());
        }
        node.events(vec![event]).await?;
        let (directory, found): (String, Option<String>) = hub.db()?.query_row(
            "SELECT working_directory, git_commit FROM attempts",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        assert_eq!(directory, "é".repeat(2048));
        assert_eq!(found, stored, "{commit:?}");
        hub.shutdown().await?;
    }
    Ok(())
}

#[tokio::test]
async fn session_info_creates_the_session_when_job_started_had_no_id() -> TestResult {
    let hub = TestHub::start_with(&config()).await?;
    let mut node = node(&hub).await?;
    let start = running(&hub, &mut node, "claude", None).await?;
    assert_eq!(hub.count("SELECT count(*) FROM sessions")?, 0);
    node.events(vec![KnownEvent::SessionInfo(SessionInfoEvent {
        session_id: Some(SessionId::new("sess-late")),
        cli_version: Some("2.3.4".into()),
        ..session_info(&start)
    })])
    .await?;
    let (runtime, job, cli, started): (String, i64, String, Option<i64>) = hub.db()?.query_row(
        "SELECT runtime, job, cli_version, node_started_at_ms FROM sessions WHERE session_id = 'sess-late'",
        [],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
    )?;
    assert_eq!(
        (runtime.as_str(), job, cli.as_str()),
        ("claude-code", start.job.get() as i64, "2.3.4")
    );
    assert!(
        started.is_some(),
        "the attempt's start time is the session's"
    );
    let attempt_session: String = hub.db()?.query_row(
        "SELECT session_id FROM attempts WHERE job = ?1",
        [start.job.get() as i64],
        |r| r.get(0),
    )?;
    assert_eq!(attempt_session, "sess-late");

    // An attempt this node does not run changes nothing.
    node.events(vec![KnownEvent::SessionInfo(SessionInfoEvent {
        job: start.job,
        attempt: AttemptNo::FIRST,
        lease_epoch: LeaseEpoch::new(start.lease_epoch.get() + 100),
        session_id: Some(SessionId::new("sess-foreign")),
        ..session_info(&start)
    })])
    .await?;
    assert_eq!(
        hub.count("SELECT count(*) FROM sessions WHERE session_id = 'sess-foreign'")?,
        0
    );
    assert_eq!(stored(&hub, "session_info")?, vec![(1, None), (0, None)]);
    hub.shutdown().await
}

/// Dispatches `agent` and reports only `job_accepted`: the attempt has no session yet.
async fn accepted(hub: &TestHub, node: &mut FakeNode, agent: &str) -> TestResult<StartJob> {
    hub.api.dispatch_ok(agent, "x").await?;
    let start = start_job(node).await?;
    node.events(vec![KnownEvent::JobAccepted(JobAccepted {
        job: start.job,
        attempt: start.attempt,
        lease_epoch: start.lease_epoch,
    })])
    .await?;
    Ok(start)
}

/// `cli_version, model, billing_mode, account_hmac, transcript_path` of a session row.
type SessionRow = (
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
);

fn session_row(hub: &TestHub, session: &str) -> TestResult<SessionRow> {
    Ok(hub.db()?.query_row(
        "SELECT cli_version, model, billing_mode, account_hmac, transcript_path FROM sessions
          WHERE session_id = ?1",
        [session],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
    )?)
}

/// A `session_info` that arrives before the session row exists is not lost: its fields
/// are applied when `job_started` creates the row, and a session row a `session_info`
/// created still gets what only `job_started` knows.
#[tokio::test]
async fn session_info_before_job_started_is_kept() -> TestResult {
    let hub = TestHub::start_with(&config()).await?;
    let mut node = node(&hub).await?;
    let hmac = AccountHmac::from_bytes([3; 32]);

    // Without a session id: nothing to attach it to yet.
    let start = accepted(&hub, &mut node, "claude").await?;
    let mut early = session_info(&start);
    early.cli_version = Some("2.3.6".into());
    early.billing_mode = Some(BillingMode::Subscription);
    node.events(vec![KnownEvent::SessionInfo(early)]).await?;
    let mut account = session_info(&start);
    account.account_hmac = Some(hmac);
    node.events(vec![KnownEvent::SessionInfo(account)]).await?;
    assert_eq!(hub.count("SELECT count(*) FROM sessions")?, 0);
    let mut with_transcript = started(&start, Some("sess-early"));
    if let KnownEvent::JobStarted(e) = &mut with_transcript {
        e.transcript_path = Some("/home/me/.claude/projects/p/sess-early.jsonl".into());
    }
    node.events(vec![with_transcript]).await?;
    assert_eq!(
        session_row(&hub, "sess-early")?,
        (
            // What the session reported wins over job_started's.
            Some("2.3.6".into()),
            Some("model-a".into()),
            Some("subscription".into()),
            Some(hmac.to_hex()),
            Some("/home/me/.claude/projects/p/sess-early.jsonl".into())
        )
    );
    node.events(vec![finished(&start)]).await?;

    // With a session id: the row is created by session_info, job_started adds to it.
    let start = accepted(&hub, &mut node, "claude").await?;
    let mut first = session_info(&start);
    first.cli_version = Some("2.3.7".into());
    node.events(vec![KnownEvent::SessionInfo(first)]).await?;
    let mut second = session_info(&start);
    second.session_id = Some(SessionId::new("sess-first"));
    second.model = Some("model-served".into());
    node.events(vec![KnownEvent::SessionInfo(second)]).await?;
    let mut with_transcript = started(&start, Some("sess-first"));
    if let KnownEvent::JobStarted(e) = &mut with_transcript {
        e.transcript_path = Some("/home/me/t.jsonl".into());
    }
    node.events(vec![with_transcript]).await?;
    assert_eq!(
        session_row(&hub, "sess-first")?,
        (
            Some("2.3.7".into()),
            Some("model-served".into()),
            None,
            None,
            Some("/home/me/t.jsonl".into())
        )
    );
    let started_at: Option<i64> = hub.db()?.query_row(
        "SELECT node_started_at_ms FROM sessions WHERE session_id = 'sess-first'",
        [],
        |r| r.get(0),
    )?;
    assert!(started_at.is_some());
    hub.shutdown().await
}

/// `attempts.concurrent_jobs` counts the other attempts of the same account that ran at
/// the same time, once the attempt ended; an account learnt later counts too.
#[tokio::test]
async fn concurrent_jobs_count_attempts_of_the_same_account() -> TestResult {
    let hub = TestHub::start_with(&config()).await?;
    let mut info = node_info(&[]);
    info.allowed_runtimes.push(RuntimeId::ClaudeCode);
    info.max_parallel = 4;
    let mut node = hub.node("win-laptop", info).await?;
    let one = AccountHmac::from_bytes([1; 32]);
    let two = AccountHmac::from_bytes([2; 32]);
    let account = |start: &StartJob, hmac| {
        let mut info = session_info(start);
        info.account_hmac = Some(hmac);
        KnownEvent::SessionInfo(info)
    };
    let concurrent = |hub: &TestHub, start: &StartJob| -> TestResult<Option<i64>> {
        Ok(hub.db()?.query_row(
            "SELECT concurrent_jobs FROM attempts WHERE job = ?1",
            [start.job.get() as i64],
            |r| r.get(0),
        )?)
    };
    let a = running(&hub, &mut node, "tester", Some("thread-a")).await?;
    let b = running(&hub, &mut node, "tester", Some("thread-b")).await?;
    let c = running(&hub, &mut node, "tester", Some("thread-c")).await?;
    node.events(vec![account(&a, one), account(&c, two)])
        .await?;

    // B's account is not known yet, C's is another.
    node.events(vec![finished(&a)]).await?;
    assert_eq!(concurrent(&hub, &a)?, Some(0));
    assert_eq!(concurrent(&hub, &b)?, None, "still running");
    // B turns out to share A's account: A is counted again.
    node.events(vec![account(&b, one)]).await?;
    assert_eq!(concurrent(&hub, &a)?, Some(1));
    node.events(vec![finished(&b), finished(&c)]).await?;
    assert_eq!(concurrent(&hub, &b)?, Some(1));
    assert_eq!(concurrent(&hub, &c)?, Some(0));

    // Later, after both ended: no overlap. Without an account: no count.
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    let d = running(&hub, &mut node, "tester", Some("thread-d")).await?;
    let e = running(&hub, &mut node, "tester", Some("thread-e")).await?;
    node.events(vec![account(&d, one)]).await?;
    node.events(vec![finished(&d), finished(&e)]).await?;
    assert_eq!(concurrent(&hub, &d)?, Some(0));
    assert_eq!(concurrent(&hub, &e)?, None);
    assert_eq!(concurrent(&hub, &a)?, Some(1), "unchanged");
    hub.shutdown().await
}

#[tokio::test]
async fn a_subagent_step_keeps_its_parent_call() -> TestResult {
    let hub = TestHub::start_with(&config()).await?;
    let mut node = node(&hub).await?;
    let start = running(&hub, &mut node, "claude", Some("sess-1")).await?;
    let step = |seq, parent: Option<&str>| {
        KnownEvent::Step(StepEvent {
            job: start.job,
            lease_epoch: start.lease_epoch,
            step: Step {
                attempt: start.attempt,
                seq,
                node_time: Timestamp::now(),
                source: None,
                parser_version: "test/1".into(),
                truncated: false,
                turn_id: None,
                parent_call_id: parent.map(str::to_owned),
                payload: StepPayload::Message {
                    markdown: "m".into(),
                },
            },
        })
    };
    node.events(vec![step(1, None), step(2, Some("call-7"))])
        .await?;
    let db = hub.db()?;
    let parents: Vec<Option<String>> = db
        .prepare("SELECT parent_call_id FROM steps ORDER BY seq")?
        .query_map([], |r| r.get(0))?
        .collect::<Result<_, _>>()?;
    assert_eq!(parents, vec![None, Some("call-7".into())]);
    hub.shutdown().await
}

#[tokio::test]
async fn usage_summaries_are_kept_per_source() -> TestResult {
    let hub = TestHub::start_with(&config()).await?;
    let mut node = node(&hub).await?;
    let start = running(&hub, &mut node, "tester", Some("thread-1")).await?;
    let summary = |source, records, dropped| {
        KnownEvent::UsageSummary(UsageSummaryEvent {
            job: start.job,
            attempt: start.attempt,
            lease_epoch: start.lease_epoch,
            source,
            records,
            dropped,
        })
    };
    node.events(vec![
        summary(UsageSource::CodexRollout, 3, 0),
        summary(UsageSource::Otel, 5, 1),
        // A repeated summary replaces the earlier one.
        summary(UsageSource::Otel, 6, 0),
    ])
    .await?;
    let db = hub.db()?;
    let rows: Vec<(String, i64, i64)> = db
        .prepare("SELECT source, records, dropped FROM usage_sources ORDER BY source")?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
        .collect::<Result<_, _>>()?;
    assert_eq!(
        rows,
        vec![("codex_rollout".into(), 3, 0), ("otel".into(), 6, 0)]
    );
    hub.shutdown().await
}

/// `job, signal, name, node_at_ms, attributes_json, body_json` of an `otel_events` row.
type OtelRow = (Option<i64>, String, String, i64, String, Option<String>);

#[tokio::test]
async fn otel_records_become_rows() -> TestResult {
    let hub = TestHub::start_with(&config()).await?;
    let mut node = node(&hub).await?;
    let start = running(&hub, &mut node, "claude", Some("sess-1")).await?;
    let record_time: Timestamp = "2026-12-22T15:01:00.125Z".parse()?;
    let attributed = KnownEvent::Otel(OtelEvent {
        job: Some(start.job),
        attempt: Some(start.attempt),
        lease_epoch: Some(start.lease_epoch),
        signal: OtelSignal::Logs,
        records: vec![
            OtelRecord {
                name: "claude_code.api_request".into(),
                time: Some(record_time),
                attributes: json!({"request_id": "req_1", "input_tokens": 10})
                    .as_object()
                    .cloned()
                    .unwrap_or_default(),
                value: None,
                body: Some(json!("claude_code.api_request")),
            },
            OtelRecord {
                name: "claude_code.token.usage".into(),
                time: None,
                attributes: serde_json::Map::new(),
                value: Some(serde_json::Number::from(1500)),
                body: None,
            },
        ],
        truncated: false,
    });
    let unattributed = KnownEvent::Otel(OtelEvent {
        job: None,
        attempt: None,
        lease_epoch: None,
        signal: OtelSignal::Metrics,
        records: vec![OtelRecord {
            name: "node.metric".into(),
            time: None,
            attributes: serde_json::Map::new(),
            value: None,
            body: None,
        }],
        truncated: false,
    });
    let foreign = KnownEvent::Otel(OtelEvent {
        lease_epoch: Some(LeaseEpoch::new(start.lease_epoch.get() + 100)),
        ..match &attributed {
            KnownEvent::Otel(e) => e.clone(),
            _ => return Err("not otel".into()),
        }
    });
    let before = Timestamp::now();
    node.events(vec![attributed, unattributed, foreign]).await?;
    let db = hub.db()?;
    let rows: Vec<OtelRow> = db
        .prepare(
            "SELECT job, signal, name, node_at_ms, attributes_json, body_json FROM otel_events ORDER BY id",
        )?
        .query_map([], |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
                r.get(5)?,
            ))
        })?
        .collect::<Result<_, _>>()?;
    assert_eq!(rows.len(), 3, "the foreign attempt's records are ignored");
    let job = Some(start.job.get() as i64);
    assert_eq!((rows[0].0, rows[0].1.as_str()), (job, "logs"));
    assert_eq!(rows[0].2, "claude_code.api_request");
    assert_eq!(rows[0].3, record_time.unix_millis() as i64);
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&rows[0].4)?,
        json!({"request_id": "req_1", "input_tokens": 10})
    );
    assert_eq!(
        rows[0]
            .5
            .as_deref()
            .map(serde_json::from_str::<serde_json::Value>)
            .transpose()?,
        Some(json!({"body": "claude_code.api_request"}))
    );
    // Without its own time a record takes the envelope's node time.
    assert!(rows[1].3 >= before.unix_millis() as i64 - 1000);
    assert_eq!(
        rows[1]
            .5
            .as_deref()
            .map(serde_json::from_str::<serde_json::Value>)
            .transpose()?,
        Some(json!({"value": 1500}))
    );
    assert_eq!(
        (rows[2].0, rows[2].1.as_str(), rows[2].5.clone()),
        (None, "metrics", None)
    );
    hub.shutdown().await
}

#[tokio::test]
async fn quota_snapshots_and_rate_limit_status_are_stored() -> TestResult {
    let hub = TestHub::start_with(&config()).await?;
    let mut node = node(&hub).await?;
    let start = running(&hub, &mut node, "claude", Some("sess-1")).await?;
    let limit = |status| {
        KnownEvent::RateLimit(RateLimitEvent {
            job: Some(start.job),
            attempt: Some(start.attempt),
            lease_epoch: Some(start.lease_epoch),
            snapshot: snapshot(status),
        })
    };
    node.events(vec![
        limit(Some(RateLimitStatus::AllowedWarning)),
        limit(None),
    ])
    .await?;
    let mut unknown = serde_json::to_value(limit(Some(RateLimitStatus::Allowed)))?;
    unknown["snapshot"]["status"] = json!("throttled");
    let seq = node.next_seq;
    node.next_seq += 1;
    node.send_raw_events(vec![(seq, unknown)]).await?;
    node.events(vec![finished(&start)]).await?;
    let db = hub.db()?;
    let statuses: Vec<Option<String>> = db
        .prepare("SELECT status FROM rate_limits ORDER BY id")?
        .query_map([], |r| r.get(0))?
        .collect::<Result<_, _>>()?;
    assert_eq!(statuses, vec![Some("allowed_warning".into()), None, None]);
    assert_eq!(stored(&hub, "rate_limit")?, vec![(1, None); 3]);
    let (start_json, end_json): (String, String) = db.query_row(
        "SELECT quota_start_json, quota_end_json FROM attempts WHERE job = ?1",
        [start.job.get() as i64],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let start_json: serde_json::Value = serde_json::from_str(&start_json)?;
    let end_json: serde_json::Value = serde_json::from_str(&end_json)?;
    assert_eq!(start_json[0]["status"], "allowed");
    assert_eq!(start_json[0]["limitId"], "five_hour");
    assert_eq!(end_json[0]["status"], "rejected");
    hub.shutdown().await
}

/// What protocol 1.2 adds to quota snapshots, and the commit of a worktree, reach their
/// columns; a snapshot without them leaves NULL.
#[tokio::test]
async fn credits_and_the_checked_out_commit_are_stored() -> TestResult {
    let hub = TestHub::start_with(&config()).await?;
    let mut node = node(&hub).await?;
    let job = hub.api.dispatch_ok("claude", "x").await?;
    let start = start_job(&mut node).await?;
    let commit = "0123456789abcdef0123456789abcdef01234567";
    let mut begun = started(&start, Some("sess-1"));
    if let KnownEvent::JobStarted(e) = &mut begun {
        e.commit = Some(commit.into());
    }
    let limit = |snapshot| {
        KnownEvent::RateLimit(RateLimitEvent {
            job: None,
            attempt: None,
            lease_epoch: None,
            snapshot,
        })
    };
    node.events(vec![
        begun,
        limit(RateLimitSnapshot {
            credits: Some(CreditsSnapshot {
                has_credits: true,
                unlimited: false,
            }),
            spend_limit_reached: Some(false),
            main: Some(true),
            ..snapshot(None)
        }),
        limit(snapshot(None)),
    ])
    .await?;
    let view = hub.api.job(job).await?;
    assert_eq!(view["commit"], commit);
    assert_eq!(view["workingDirectory"], "/work/repo");
    assert_eq!(view["targetNode"], json!(null));
    type Row = [Option<i64>; 4];
    let rows: Vec<Row> = hub
        .db()?
        .prepare(
            "SELECT has_credits, unlimited_credits, spend_limit_reached, main_limit
             FROM rate_limits ORDER BY id",
        )?
        .query_map([], |r| Ok([r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?]))?
        .collect::<Result<_, _>>()?;
    assert_eq!(rows, [[Some(1), Some(0), Some(0), Some(1)], [None; 4]]);
    hub.shutdown().await
}

/// Claude Code's telemetry records are its usage of record unless the node derived their
/// request id; Codex's are auxiliary (ADR 0023). `JobView.usage` says what the counts are
/// made of.
#[tokio::test]
async fn usage_roles_follow_the_runtime() -> TestResult {
    let hub = TestHub::start_with(&config()).await?;
    let mut node = node(&hub).await?;
    let codex = running(&hub, &mut node, "tester", Some("thread-1")).await?;
    let view = hub.api.job(codex.job.get()).await?;
    assert_eq!(view["usage"], json!({"source": "none", "reconciled": null}));
    node.events(vec![
        usage(&codex, UsageSource::Otel, "codex-otel-1", true),
        KnownEvent::UsageTotals(qarig_protocol::node::UsageTotalsEvent {
            job: codex.job,
            attempt: codex.attempt,
            lease_epoch: codex.lease_epoch,
            totals: qarig_protocol::usage::CumulativeUsage {
                session_id: None,
                tokens: TokenCounts::default(),
                raw_usage_json: json!({}),
            },
        }),
    ])
    .await?;
    let view = hub.api.job(codex.job.get()).await?;
    assert_eq!(view["usage"]["source"], "totals_only");
    node.events(vec![usage(
        &codex,
        UsageSource::CodexRollout,
        "resp_1",
        false,
    )])
    .await?;
    node.events(vec![finished(&codex)]).await?;

    let claude = running(&hub, &mut node, "claude", Some("sess-1")).await?;
    node.events(vec![
        usage(&claude, UsageSource::Otel, "req_1", false),
        usage(&claude, UsageSource::Otel, "sess-1#2", true),
    ])
    .await?;
    let db = hub.db()?;
    let roles: Vec<(String, String)> = db
        .prepare("SELECT request_id, role FROM usage_requests ORDER BY id")?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<Result<_, _>>()?;
    assert_eq!(
        roles,
        vec![
            ("codex-otel-1".into(), "auxiliary".into()),
            ("resp_1".into(), "authoritative".into()),
            ("req_1".into(), "authoritative".into()),
            ("sess-1#2".into(), "auxiliary".into()),
        ]
    );
    let view = hub.api.job(codex.job.get()).await?;
    assert_eq!(
        view["usage"],
        json!({"source": "per_request", "reconciled": null})
    );
    hub.write_db(&format!(
        "UPDATE attempts SET usage_reconciled = 0 WHERE job = {}",
        codex.job.get()
    ))?;
    let view = hub.api.job(codex.job.get()).await?;
    assert_eq!(view["usage"]["reconciled"], false);
    let view = hub.api.job(claude.job.get()).await?;
    assert_eq!(view["usage"]["source"], "per_request");
    assert_eq!(
        view["tokens"]["inputUncached"], 10,
        "only the authoritative row counts"
    );
    hub.shutdown().await
}

#[tokio::test]
async fn welcome_carries_the_account_key_from_protocol_1_1() -> TestResult {
    let hub = TestHub::start().await?;
    let file = std::fs::read_to_string(hub.data_dir().join("secrets").join("account-hmac-key"))?;
    let current = hub.node("node-a", node_info(&[])).await?;
    assert_eq!(
        current.welcome.account_hmac_key.map(|k| k.to_hex()),
        Some(file.trim().to_owned())
    );
    let mut spec = NodeSpec::new(hub.provision("node-b").await?, node_info(&[]));
    spec.protocol = ProtocolVersion::new(1, 0);
    let older = FakeNode::connect(&hub.hub.node_url(), spec)
        .await?
        .map_err(|r| format!("{r:?}"))?;
    assert_eq!(older.welcome.protocol, Some(ProtocolVersion::new(1, 0)));
    assert_eq!(older.welcome.account_hmac_key, None);
    hub.shutdown().await
}
