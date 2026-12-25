//! Usage reconciliation through the node protocol (`docs/data-model.md` §4): the hub
//! reconciles an attempt whenever its usage, totals, source reports, end or dropped
//! usage markers arrive, whatever their order, and matches Codex telemetry to rollout
//! records.

mod common;

use common::{FakeNode, TestHub, TestResult, node_info};
use qarig_protocol::domain::Outcome;
use qarig_protocol::ids::SessionId;
use qarig_protocol::node::{
    DroppedEvent, ExitInfo, HubFrame, JobAccepted, JobFinished, JobStarted, KnownEvent, ProcessEnd,
    ProcessIdentity, StartJob, UsageEvent, UsageSummaryEvent, UsageTotalsEvent,
};
use qarig_protocol::usage::{CumulativeUsage, TokenCounts, UsageRecord, UsageSource};
use serde_json::{Value, json};

/// Takes the next attempt (skipping `collect` for earlier ones) and reports it running.
async fn running(hub: &TestHub, node: &mut FakeNode) -> TestResult<StartJob> {
    hub.api.dispatch_ok("tester", "x").await?;
    let start = loop {
        match node.command().await? {
            HubFrame::StartJob(start) => break start,
            HubFrame::Collect(_) => {}
            other => return Err(format!("expected start_job, got {other:?}").into()),
        }
    };
    node.events(vec![
        KnownEvent::JobAccepted(JobAccepted {
            job: start.job,
            attempt: start.attempt,
            lease_epoch: start.lease_epoch,
        }),
        KnownEvent::JobStarted(JobStarted {
            job: start.job,
            attempt: start.attempt,
            lease_epoch: start.lease_epoch,
            session_id: Some(SessionId::new(session(&start))),
            process: ProcessIdentity {
                pid: 4242,
                start_time: 7,
            },
            runtime_version: Some("0.180.0".into()),
            working_directory: "/home/me/project".into(),
            transcript_path: None,
            model: None,
            quota_start: None,
            commit: None,
        }),
    ])
    .await?;
    Ok(start)
}

fn session(start: &StartJob) -> String {
    format!("thr-{}", start.job.get())
}

fn tokens(input_uncached: u64, cache_read: u64, output: u64) -> TokenCounts {
    TokenCounts {
        input_uncached,
        cache_read,
        cache_write: 0,
        output,
        reasoning: None,
    }
}

/// A usage event; rollout records carry the thread's running total after them.
fn usage(
    start: &StartJob,
    source: UsageSource,
    request_id: &str,
    counts: TokenCounts,
    thread: Option<TokenCounts>,
) -> KnownEvent {
    let raw = match thread {
        Some(t) => json!({
            "usage": {},
            "thread_token_usage": {
                "input_tokens": t.input_uncached + t.cache_read,
                "cached_input_tokens": t.cache_read,
                "output_tokens": t.output,
            }
        }),
        None => json!({}),
    };
    KnownEvent::Usage(UsageEvent {
        job: start.job,
        attempt: start.attempt,
        lease_epoch: start.lease_epoch,
        record: UsageRecord {
            source,
            request_id: format!("{}{request_id}", start.job.get()),
            session_id: Some(SessionId::new(session(start))),
            turn_id: None,
            at: None,
            model_requested: None,
            model_served: None,
            tokens: counts,
            raw_usage_json: raw,
            request_id_derived: source == UsageSource::Otel,
        },
    })
}

fn summary(start: &StartJob, source: UsageSource, records: u64) -> KnownEvent {
    KnownEvent::UsageSummary(UsageSummaryEvent {
        job: start.job,
        attempt: start.attempt,
        lease_epoch: start.lease_epoch,
        source,
        records,
        dropped: 0,
    })
}

fn totals(start: &StartJob, counts: TokenCounts) -> KnownEvent {
    KnownEvent::UsageTotals(UsageTotalsEvent {
        job: start.job,
        attempt: start.attempt,
        lease_epoch: start.lease_epoch,
        totals: CumulativeUsage {
            session_id: None,
            tokens: counts,
            raw_usage_json: json!({}),
        },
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
        quota_end: None,
        checks: vec![],
    })
}

/// What spike S4 saw for one Codex attempt: two rollout records adding up to the totals
/// and three telemetry requests, the first a 2-token background request.
struct Codex {
    rollout: Vec<KnownEvent>,
    otel: Vec<KnownEvent>,
    totals: KnownEvent,
    summaries: Vec<KnownEvent>,
    finished: KnownEvent,
}

fn codex(start: &StartJob) -> Codex {
    let first = tokens(800, 200, 50);
    let second = tokens(700, 300, 30);
    let all = tokens(1500, 500, 80);
    Codex {
        rollout: vec![
            usage(
                start,
                UsageSource::CodexRollout,
                "-resp-1",
                first,
                Some(first),
            ),
            usage(
                start,
                UsageSource::CodexRollout,
                "-resp-2",
                second,
                Some(all),
            ),
        ],
        otel: vec![
            usage(start, UsageSource::Otel, ":1", tokens(2, 0, 0), None),
            usage(start, UsageSource::Otel, ":2", first, None),
            usage(start, UsageSource::Otel, ":3", second, None),
        ],
        totals: totals(start, all),
        summaries: vec![
            summary(start, UsageSource::CodexRollout, 2),
            summary(start, UsageSource::Otel, 3),
        ],
        finished: finished(start),
    }
}

/// `usage_reconciled` and `usage_mismatch_json` of the attempt.
fn result(hub: &TestHub, start: &StartJob) -> TestResult<(Option<i64>, Option<Value>)> {
    let (reconciled, details): (Option<i64>, Option<String>) = hub.db()?.query_row(
        "SELECT usage_reconciled, usage_mismatch_json FROM attempts WHERE job = ?1",
        [start.job.get() as i64],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    Ok((
        reconciled,
        details.map(|d| serde_json::from_str(&d)).transpose()?,
    ))
}

/// `request_id, role, matched request_id` of the attempt's rows, by request id.
fn roles(hub: &TestHub, start: &StartJob) -> TestResult<Vec<(String, String, Option<String>)>> {
    let db = hub.db()?;
    let mut select = db.prepare(
        "SELECT u.request_id, u.role, m.request_id FROM usage_requests u
           LEFT JOIN usage_requests m ON m.id = u.matches
          WHERE u.job = ?1 ORDER BY u.request_id",
    )?;
    let rows = select
        .query_map([start.job.get() as i64], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })?
        .collect::<Result<_, _>>()?;
    Ok(rows)
}

#[tokio::test]
async fn codex_usage_reconciles_whatever_the_order_of_arrival() -> TestResult {
    let hub = TestHub::start().await?;
    let mut node = hub.node("win-laptop", node_info(&[])).await?;
    for order in 0..3 {
        let start = running(&hub, &mut node).await?;
        let Codex {
            rollout,
            otel,
            totals,
            summaries,
            finished,
        } = codex(&start);
        let batches: Vec<Vec<KnownEvent>> = match order {
            // Lifecycle first, as the outbox sends them: the reports overtake the rows.
            0 => vec![vec![finished], summaries, vec![totals], otel, rollout],
            // Rows first.
            1 => vec![
                [rollout, otel, vec![totals]].concat(),
                summaries,
                vec![finished],
            ],
            // One event per batch, interleaved.
            _ => {
                let mut all = vec![totals];
                for (a, b) in rollout.into_iter().zip(otel.clone()) {
                    all.extend([a, b]);
                }
                all.extend(otel.into_iter().skip(2));
                all.extend(summaries);
                all.push(finished);
                all.into_iter().map(|e| vec![e]).collect()
            }
        };
        let last = batches.len() - 1;
        for (n, batch) in batches.into_iter().enumerate() {
            node.events(batch).await?;
            if n < last {
                assert_eq!(result(&hub, &start)?.0, None, "order {order}, batch {n}");
            }
        }
        let (reconciled, details) = result(&hub, &start)?;
        assert_eq!(reconciled, Some(1), "order {order}: {details:?}");
        let details = details.ok_or("no details")?;
        assert_eq!(details["totalsLag"], 0);
        assert_eq!(details["rolloutAddsUp"], true);
        assert_eq!(details["telemetry"], json!({"matched": 2, "unmatched": 1}));
        let job = start.job.get();
        let id = |suffix: &str| format!("{job}{suffix}");
        assert_eq!(
            roles(&hub, &start)?,
            vec![
                (id("-resp-1"), "authoritative".into(), None),
                (id("-resp-2"), "authoritative".into(), None),
                (id(":1"), "auxiliary".into(), None),
                (id(":2"), "cross_check".into(), Some(id("-resp-1"))),
                (id(":3"), "cross_check".into(), Some(id("-resp-2"))),
            ],
            "order {order}"
        );
        let view = hub.api.job(job).await?;
        assert_eq!(
            view["usage"],
            json!({"source": "per_request", "reconciled": true})
        );
        assert_eq!(view["tokens"]["output"], 80);
    }
    hub.shutdown().await
}

/// Totals one request behind the rollout, as a stopped turn leaves them, are a lag; a
/// rollout that does not add up is a mismatch.
#[tokio::test]
async fn codex_totals_may_lag_but_the_rollout_must_add_up() -> TestResult {
    let hub = TestHub::start().await?;
    let mut node = hub.node("win-laptop", node_info(&[])).await?;

    let start = running(&hub, &mut node).await?;
    let codex = codex(&start);
    node.events(
        [
            codex.rollout,
            vec![totals(&start, tokens(800, 200, 50))],
            vec![summary(&start, UsageSource::CodexRollout, 2)],
            vec![codex.finished],
        ]
        .concat(),
    )
    .await?;
    let (reconciled, details) = result(&hub, &start)?;
    assert_eq!(reconciled, Some(1), "{details:?}");
    let details = details.ok_or("no details")?;
    assert_eq!(details["totalsLag"], 1);
    assert_eq!(details["classes"]["output"]["difference"], 30);
    assert!(details.get("telemetry").is_none(), "no telemetry reported");

    let start = running(&hub, &mut node).await?;
    let first = tokens(800, 200, 50);
    let short = tokens(700, 300, 23);
    let all = tokens(1500, 500, 80);
    node.events(vec![
        usage(&start, UsageSource::CodexRollout, "-r1", first, Some(first)),
        usage(&start, UsageSource::CodexRollout, "-r2", short, Some(all)),
        totals(&start, all),
        summary(&start, UsageSource::CodexRollout, 2),
        finished(&start),
    ])
    .await?;
    let (reconciled, details) = result(&hub, &start)?;
    assert_eq!(reconciled, Some(0));
    let details = details.ok_or("no details")?;
    assert_eq!(details["rolloutAddsUp"], false);
    assert_eq!(
        details["classes"]["output"],
        json!({"authoritative": 73, "totals": 80, "difference": -7})
    );
    let view = hub.api.job(start.job.get()).await?;
    assert_eq!(view["usage"]["reconciled"], false);
    hub.shutdown().await
}

/// A record the node dropped after reporting its source arrives as a `dropped` marker
/// only: the hub stops waiting and records a mismatch that says so.
#[tokio::test]
async fn a_dropped_usage_record_ends_the_wait_as_a_mismatch() -> TestResult {
    let hub = TestHub::start().await?;
    let mut node = hub.node("win-laptop", node_info(&[])).await?;
    let start = running(&hub, &mut node).await?;
    let mut codex = codex(&start);
    codex.rollout.pop();
    node.events(
        [
            codex.rollout,
            vec![codex.totals],
            vec![summary(&start, UsageSource::CodexRollout, 2)],
            vec![codex.finished],
        ]
        .concat(),
    )
    .await?;
    assert_eq!(result(&hub, &start)?, (None, None), "waiting for a row");
    node.events(vec![KnownEvent::Dropped(DroppedEvent {
        original_kind: "usage".into(),
        original_bytes: 900,
        job: Some(start.job),
        attempt: Some(start.attempt),
        lease_epoch: Some(start.lease_epoch),
    })])
    .await?;
    let (reconciled, details) = result(&hub, &start)?;
    assert_eq!(reconciled, Some(0));
    let details = details.ok_or("no details")?;
    assert_eq!(details["droppedRecords"], 1);
    assert_eq!(
        details["sources"]["codex_rollout"],
        json!({"records": 2, "rows": 1, "dropped": 0})
    );
    hub.shutdown().await
}
