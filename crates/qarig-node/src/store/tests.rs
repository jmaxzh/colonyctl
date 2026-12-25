use qarig_protocol::domain::Outcome;
use qarig_protocol::ids::AttemptNo;
use qarig_protocol::node::{
    JobAccepted, JobFinished, NodeFrame, NoticeEvent, NoticeLevel, StepEvent, encode_frame,
};
use qarig_protocol::steps::{Step, StepPayload};

use super::*;
use crate::db;

fn store_with(limits: OutboxLimits, redactor: Redactor) -> Store {
    let conn = db::open_in_memory().unwrap_or_else(|e| panic!("{e}"));
    Store::open(conn, BootId::new("boot-1"), redactor, limits).unwrap_or_else(|e| panic!("{e}"))
}

fn store() -> Store {
    store_with(OutboxLimits::default(), Redactor::default())
}

fn lifecycle(job: u64) -> NewEvent {
    KnownEvent::JobAccepted(JobAccepted {
        job: JobId::new(job),
        attempt: AttemptNo::FIRST,
        lease_epoch: LeaseEpoch::new(job),
    })
    .into()
}

fn telemetry(message: &str) -> NewEvent {
    KnownEvent::Notice(NoticeEvent {
        level: NoticeLevel::Info,
        code: "test".into(),
        message: message.to_owned(),
        job: Some(JobId::new(1)),
        attempt: Some(AttemptNo::FIRST),
        lease_epoch: Some(LeaseEpoch::new(1)),
        truncated: false,
    })
    .into()
}

fn output(text: &str) -> NewEvent {
    KnownEvent::Step(StepEvent {
        job: JobId::new(1),
        lease_epoch: LeaseEpoch::new(1),
        step: Step {
            attempt: AttemptNo::FIRST,
            seq: 1,
            node_time: Timestamp::now(),
            source: None,
            parser_version: "test/1".into(),
            truncated: false,
            turn_id: None,
            parent_call_id: None,
            payload: StepPayload::Message {
                markdown: text.to_owned(),
            },
        },
    })
    .into()
}

fn finished(error: &str) -> NewEvent {
    KnownEvent::JobFinished(JobFinished {
        job: JobId::new(1),
        attempt: AttemptNo::FIRST,
        lease_epoch: LeaseEpoch::new(1),
        outcome: Outcome::AgentError,
        verdict: None,
        exit: None,
        stop_requested: false,
        duration_ms: None,
        error: Some(error.to_owned()),
        tree_gone: true,
        truncated: false,
        quota_end: None,
        checks: vec![],
    })
    .into()
}

fn seqs(batch: &EventBatch) -> Vec<u64> {
    batch.events.iter().map(|e| e.seq.get()).collect()
}

fn stored(store: &Store, seq: u64) -> Value {
    let json: String = store
        .with_conn(|conn| {
            conn.query_row(
                "SELECT event_json FROM outbox WHERE seq = ?1",
                [seq as i64],
                |row| row.get(0),
            )
        })
        .unwrap_or_else(|e| panic!("{e}"));
    serde_json::from_str(&json).unwrap_or_else(|e| panic!("{e}"))
}

fn ack(store: &Store, upto: u64) -> AckOutcome {
    let stream = store.stream();
    store
        .ack(&Ack {
            stream_id: stream.stream_id,
            generation: stream.generation,
            upto_seq: Seq::new(upto),
        })
        .unwrap_or_else(|e| panic!("{e}"))
}

#[test]
fn lifecycle_goes_first_then_telemetry_then_output() {
    let store = store();
    let seqs_committed = store
        .append(vec![
            output("a"),
            telemetry("b"),
            lifecycle(1),
            output("c"),
            lifecycle(2),
        ])
        .unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(
        seqs_committed.iter().map(|s| s.get()).collect::<Vec<_>>(),
        vec![1, 2, 3, 4, 5]
    );
    let mut cursor = store.cursor(None);
    let batch = store
        .next_batch(&mut cursor)
        .unwrap_or_else(|e| panic!("{e}"))
        .unwrap_or_else(|| panic!("no batch"));
    assert_eq!(seqs(&batch), vec![3, 5, 2, 1, 4]);
    assert_eq!(batch.generation, Generation::new(1));
    assert!(store.next_batch(&mut cursor).ok().flatten().is_none());
    // Only events committed later are sent next; a new cursor resends everything.
    store.append(vec![output("d")]).unwrap_or_default();
    let next = store.next_batch(&mut cursor).ok().flatten();
    assert_eq!(next.as_ref().map(seqs), Some(vec![6]));
    let mut fresh = store.cursor(None);
    let again = store.next_batch(&mut fresh).ok().flatten();
    assert_eq!(again.map(|b| b.events.len()), Some(6));
}

/// The hub finishes a job when it applies `job_finished`: the job's earlier output and
/// telemetry must reach it first, however the classes are ordered.
#[test]
fn job_finished_waits_for_the_jobs_earlier_events() {
    let store = store();
    store
        .append(vec![
            output("final message"),
            telemetry("totals"),
            finished("done"),
            lifecycle(2),
        ])
        .unwrap_or_else(|e| panic!("{e}"));
    let mut cursor = store.cursor(None);
    let first = store
        .next_batch(&mut cursor)
        .unwrap_or_else(|e| panic!("{e}"))
        .unwrap_or_else(|| panic!("no batch"));
    // job_finished (3) and the lifecycle event after it (4) wait.
    assert_eq!(seqs(&first), vec![2, 1]);
    let second = store.next_batch(&mut cursor).ok().flatten();
    assert_eq!(second.as_ref().map(seqs), Some(vec![3, 4]));
    assert!(store.next_batch(&mut cursor).ok().flatten().is_none());

    // Earlier events of another job do not hold it back.
    let store = self::store();
    let other = KnownEvent::Step(StepEvent {
        job: JobId::new(9),
        lease_epoch: LeaseEpoch::new(9),
        step: Step {
            attempt: AttemptNo::FIRST,
            seq: 1,
            node_time: Timestamp::now(),
            source: None,
            parser_version: "test/1".into(),
            truncated: false,
            turn_id: None,
            parent_call_id: None,
            payload: StepPayload::Message {
                markdown: "other".to_owned(),
            },
        },
    })
    .into();
    store
        .append(vec![other, finished("done")])
        .unwrap_or_else(|e| panic!("{e}"));
    let mut cursor = store.cursor(None);
    let batch = store.next_batch(&mut cursor).ok().flatten();
    assert_eq!(batch.as_ref().map(seqs), Some(vec![2, 1]));
}

#[test]
fn batches_hold_at_most_128_events_and_one_mib() {
    let store = store();
    store
        .append((0..300).map(|i| output(&i.to_string())).collect())
        .unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(store.commits(), 1, "one commit for the whole batch");
    let mut cursor = store.cursor(None);
    let mut sizes = Vec::new();
    while let Some(batch) = store.next_batch(&mut cursor).unwrap_or_default() {
        sizes.push(batch.events.len());
    }
    assert_eq!(sizes, vec![128, 128, 44]);

    let big = "x".repeat(60 * 1024);
    let store = self::store();
    store
        .append((0..40).map(|_| output(&big)).collect())
        .unwrap_or_else(|e| panic!("{e}"));
    let mut cursor = store.cursor(None);
    let mut total = 0;
    while let Some(batch) = store.next_batch(&mut cursor).unwrap_or_default() {
        let frame =
            encode_frame(&NodeFrame::EventBatch(batch.clone())).unwrap_or_else(|e| panic!("{e}"));
        assert!(frame.len() <= MAX_FRAME_BYTES);
        assert!(batch.events.len() < 40);
        total += batch.events.len();
    }
    assert_eq!(total, 40);
}

#[test]
fn oversized_events_are_fitted_by_class() {
    let store = store();
    let huge = "y".repeat(MAX_EVENT_BYTES + 10);
    store
        .append(vec![telemetry(&huge), output(&huge), finished(&huge)])
        .unwrap_or_else(|e| panic!("{e}"));
    let marker = stored(&store, 1);
    assert_eq!(marker["kind"], "dropped");
    assert_eq!(marker["originalKind"], "notice");
    assert_eq!(marker["job"], 1);
    let step = stored(&store, 2);
    assert_eq!(step["kind"], "step");
    assert_eq!(step["step"]["truncated"], true);
    let end = stored(&store, 3);
    assert_eq!(end["kind"], "job_finished");
    assert_eq!(end["truncated"], true);
    for seq in 1..=3 {
        assert!(stored(&store, seq).to_string().len() + ENVELOPE_OVERHEAD <= MAX_EVENT_BYTES);
    }
    assert_eq!(store.stats().map(|s| s.dropped_events).ok(), Some(1));
}

#[test]
fn backlog_drops_telemetry_first_then_cuts_output_never_lifecycle() {
    let limits = OutboxLimits {
        max_bytes: 12 * 1024,
        ..OutboxLimits::default()
    };
    let store = store_with(limits, Redactor::default());
    let text = "z".repeat(2 * 1024);
    store
        .append(vec![
            telemetry(&text),
            output(&text),
            finished(&text),
            telemetry(&text),
            output(&text),
        ])
        .unwrap_or_else(|e| panic!("{e}"));
    // Under the limit: nothing changed.
    assert_eq!(stored(&store, 1)["kind"], "notice");
    // Over the limit: the telemetry goes first, oldest first.
    store
        .append(vec![finished(&text), finished(&text)])
        .unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(stored(&store, 1)["kind"], "dropped");
    assert_eq!(stored(&store, 4)["kind"], "dropped");
    assert_eq!(stored(&store, 2)["step"]["truncated"], false);
    // Still over: output text is cut to a summary.
    store
        .append(vec![finished(&text), finished(&text)])
        .unwrap_or_else(|e| panic!("{e}"));
    let step = stored(&store, 2);
    assert_eq!(step["step"]["truncated"], true);
    assert_eq!(
        step["step"]["payload"]["markdown"].as_str().map(str::len),
        Some(SUMMARY_BYTES)
    );
    // Lifecycle events are never touched, whatever the backlog.
    for seq in [3, 6, 7, 8, 9] {
        let event = stored(&store, seq);
        assert_eq!(event["kind"], "job_finished");
        assert_eq!(event["error"].as_str().map(str::len), Some(text.len()));
    }
    assert_eq!(store.stats().map(|s| s.dropped_events).ok(), Some(2));
}

/// What comes after a commit does not make it a failure: whoever is told of one commits
/// again, or takes the job for one that was never accepted.
#[test]
fn a_commit_stands_when_the_backlog_cannot_be_reduced() {
    let limits = OutboxLimits {
        max_bytes: 1024,
        ..OutboxLimits::default()
    };
    let store = store_with(limits, Redactor::default());
    let trigger = |sql: &str| {
        store
            .with_conn(|conn| conn.execute_batch(sql))
            .unwrap_or_else(|e| panic!("{e}"));
    };
    trigger(
        "CREATE TRIGGER full BEFORE UPDATE ON outbox
         BEGIN SELECT RAISE(ABORT, 'no room'); END",
    );
    let text = "z".repeat(2 * 1024);
    let seqs = store.append(vec![telemetry(&text), lifecycle(1)]);
    assert_eq!(seqs.map(|s| s.len()).ok(), Some(2));
    assert_eq!(store.stats().map(|s| s.pending_events).ok(), Some(2));
    assert_eq!(stored(&store, 1)["kind"], "notice");
    // Once there is room again, the next commit reduces it.
    trigger("DROP TRIGGER full");
    assert!(store.append(vec![lifecycle(2)]).is_ok());
    assert_eq!(stored(&store, 1)["kind"], "dropped");
    assert_eq!(store.stats().map(|s| s.dropped_events).ok(), Some(1));
}

fn usage(epoch: u64, request: &str) -> NewEvent {
    KnownEvent::Usage(qarig_protocol::node::UsageEvent {
        job: JobId::new(1),
        attempt: AttemptNo::FIRST,
        lease_epoch: LeaseEpoch::new(epoch),
        record: qarig_protocol::usage::UsageRecord {
            source: qarig_protocol::usage::UsageSource::Otel,
            request_id: request.to_owned(),
            session_id: None,
            turn_id: None,
            at: None,
            model_requested: None,
            model_served: None,
            tokens: qarig_protocol::usage::TokenCounts::default(),
            raw_usage_json: serde_json::json!({ "pad": "u".repeat(1024) }),
            request_id_derived: true,
        },
    })
    .into()
}

/// The `usage_summary` of a source reports how many of its records were dropped: the
/// store counts the `usage` events it replaced by markers, per attempt and source.
#[test]
fn dropped_usage_is_counted_per_attempt_and_source() {
    let limits = OutboxLimits {
        max_bytes: 4 * 1024,
        ..OutboxLimits::default()
    };
    let store = store_with(limits, Redactor::default());
    store
        .append(vec![usage(7, "a"), usage(7, "b"), usage(8, "c")])
        .unwrap_or_else(|e| panic!("{e}"));
    // A lifecycle event alone over the limit: every usage event is replaced.
    let text = "z".repeat(4 * 1024);
    store
        .append(vec![finished(&text)])
        .unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(stored(&store, 1)["kind"], "dropped");
    assert_eq!(stored(&store, 1)["originalKind"], "usage");
    use qarig_protocol::usage::UsageSource::{CodexRollout, Otel};
    let take = |epoch, source| store.take_dropped_usage(LeaseEpoch::new(epoch), source);
    assert_eq!(take(7, Otel), 2);
    assert_eq!(take(7, Otel), 0, "taken");
    assert_eq!(take(8, CodexRollout), 0);
    assert_eq!(take(8, Otel), 1);
}

#[test]
fn sent_events_are_never_rewritten() {
    let limits = OutboxLimits {
        max_bytes: 4 * 1024,
        ..OutboxLimits::default()
    };
    let store = store_with(limits, Redactor::default());
    store
        .append(vec![telemetry(&"a".repeat(1024))])
        .unwrap_or_default();
    let mut cursor = store.cursor(None);
    assert!(store.next_batch(&mut cursor).ok().flatten().is_some());
    store
        .append(vec![telemetry(&"b".repeat(4 * 1024))])
        .unwrap_or_default();
    assert_eq!(stored(&store, 1)["kind"], "notice", "already sent");
    assert_eq!(stored(&store, 2)["kind"], "dropped");
}

/// After a restart the node cannot know which rows it sent before: none of them is
/// rewritten under backlog pressure (the hub may hold them, and would read a changed
/// row as a restored outbox).
#[test]
fn rows_of_an_earlier_run_are_never_rewritten() {
    let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
    let path = dir.path().join(db::DB_FILE_NAME);
    let open = || {
        let conn = db::open(&path).unwrap_or_else(|e| panic!("{e}"));
        Store::open(
            conn,
            BootId::new("boot-1"),
            Redactor::default(),
            OutboxLimits {
                max_bytes: 4 * 1024,
                ..OutboxLimits::default()
            },
        )
        .unwrap_or_else(|e| panic!("{e}"))
    };
    let first = open();
    first
        .append(vec![telemetry(&"a".repeat(1024))])
        .unwrap_or_default();
    let mut cursor = first.cursor(None);
    assert!(first.next_batch(&mut cursor).ok().flatten().is_some());
    drop(first);

    let second = open();
    second
        .append(vec![telemetry(&"b".repeat(4 * 1024))])
        .unwrap_or_default();
    assert_eq!(stored(&second, 1)["kind"], "notice", "possibly sent");
    assert_eq!(stored(&second, 2)["kind"], "dropped");
}

/// The backlog's size is kept in memory; it always equals the rows' sum.
#[test]
fn the_backlog_size_follows_commits_rewrites_acks_and_new_streams() {
    let store = store_with(
        OutboxLimits {
            max_bytes: 8 * 1024,
            ..OutboxLimits::default()
        },
        Redactor::default(),
    );
    let check = |store: &Store| {
        let summed: i64 = store
            .with_conn(|c| {
                c.query_row(
                    "SELECT coalesce(sum(bytes), 0) FROM outbox
                      WHERE stream_id = (SELECT stream_id FROM node_identity)",
                    [],
                    |r| r.get(0),
                )
            })
            .unwrap_or_else(|e| panic!("{e}"));
        let stats = store.stats().unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(stats.pending_bytes, summed as u64);
    };
    store
        .append(vec![lifecycle(1), telemetry("a"), output("b")])
        .unwrap_or_default();
    check(&store);
    store
        .append(vec![
            telemetry(&"c".repeat(6 * 1024)),
            output(&"d".repeat(6 * 1024)),
        ])
        .unwrap_or_default();
    check(&store);
    assert!(matches!(ack(&store, 2), AckOutcome::Acked { .. }));
    check(&store);
    store.start_new_stream().unwrap_or_else(|e| panic!("{e}"));
    check(&store);
    store.append(vec![output("e")]).unwrap_or_default();
    check(&store);
}

#[test]
fn secrets_are_masked_in_strings_and_keys() {
    let redactor = Redactor::default();
    redactor.add("s3cr3t-token");
    let store = store_with(OutboxLimits::default(), redactor);
    store
        .append(vec![telemetry("the token is s3cr3t-token")])
        .unwrap_or_default();
    let event = KnownEvent::Otel(qarig_protocol::node::OtelEvent {
        job: None,
        attempt: None,
        lease_epoch: None,
        signal: qarig_protocol::node::OtelSignal::Logs,
        records: vec![qarig_protocol::node::OtelRecord {
            name: "event".into(),
            time: None,
            attributes: serde_json::json!({ "s3cr3t-token": 1 })
                .as_object()
                .cloned()
                .unwrap_or_default(),
            value: None,
            body: None,
        }],
        truncated: false,
    });
    store.append(vec![event.into()]).unwrap_or_default();
    assert!(!stored(&store, 1).to_string().contains("s3cr3t"));
    assert!(!stored(&store, 2).to_string().contains("s3cr3t"));
}

/// `session_info.envFingerprintJson` above its limit is left out and the event marked
/// `truncated`; the rest of the event is kept (protocol §6.3, §10).
#[test]
fn an_oversized_fingerprint_is_left_out_of_session_info() {
    let store = store();
    let big = "x".repeat(qarig_protocol::node::limits::MAX_ENV_FINGERPRINT_JSON_BYTES);
    let event = KnownEvent::SessionInfo(qarig_protocol::node::SessionInfoEvent {
        job: JobId::new(1),
        attempt: AttemptNo::FIRST,
        lease_epoch: LeaseEpoch::new(1),
        session_id: None,
        cli_version: Some("2.3.4".into()),
        model: None,
        billing_mode: None,
        account_hmac: None,
        env_fingerprint: Some(qarig_protocol::Sha256Digest::of(b"env")),
        env_fingerprint_json: serde_json::json!({ "big": big }).as_object().cloned(),
        active_mcp: None,
        truncated: false,
    });
    store
        .append(vec![event.into()])
        .unwrap_or_else(|e| panic!("{e}"));
    let value = stored(&store, 1);
    assert_eq!(value["kind"], "session_info");
    assert!(value["envFingerprintJson"].is_null());
    assert_eq!(value["truncated"], true);
    assert_eq!(value["cliVersion"], "2.3.4");
    assert!(value["envFingerprint"].is_string());
}

#[test]
fn acks_delete_in_chunks_and_ignore_other_streams() {
    let store = store();
    store
        .append((0..2500).map(|i| output(&i.to_string())).collect())
        .unwrap_or_else(|e| panic!("{e}"));
    let stream = store.stream();
    let other = store
        .ack(&Ack {
            stream_id: stream.stream_id,
            generation: Generation::new(7),
            upto_seq: Seq::new(10),
        })
        .unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(other, AckOutcome::Ignored);
    let foreign = store
        .ack(&Ack {
            stream_id: StreamId::new_random(),
            generation: stream.generation,
            upto_seq: Seq::new(10),
        })
        .unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(foreign, AckOutcome::Ignored);
    assert_eq!(
        ack(&store, 2501),
        AckOutcome::Ignored,
        "beyond the highest seq"
    );
    assert_eq!(
        ack(&store, 2400),
        AckOutcome::Acked {
            upto: 2400,
            deleted: 2400
        }
    );
    assert_eq!(ack(&store, 2000), AckOutcome::Unchanged);
    let stats = store.stats().unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(stats.pending_events, 100);
    let position = store.position().unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(position.acked_seq, Some(Seq::new(2400)));
    assert_eq!(position.highest_seq, Some(Seq::new(2500)));
    // A cumulative ack below a gap: lifecycle 2502 overtook output 2401..2500; the hub
    // acknowledges up to 2450 and the rest is kept.
    store.append(vec![lifecycle(9)]).unwrap_or_default();
    assert!(matches!(
        ack(&store, 2450),
        AckOutcome::Acked { deleted: 50, .. }
    ));
    let mut cursor = store.cursor(Some(Seq::new(2450)));
    let batch = store.next_batch(&mut cursor).ok().flatten();
    let sent = batch.map(|b| seqs(&b)).unwrap_or_default();
    assert_eq!(sent.first(), Some(&2501));
    assert_eq!(sent.len(), 51);
}

#[test]
fn state_survives_a_reopen() {
    let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
    let path = dir.path().join(db::DB_FILE_NAME);
    let open = || {
        let conn = db::open(&path).unwrap_or_else(|e| panic!("{e}"));
        Store::open(
            conn,
            BootId::new("boot-1"),
            Redactor::default(),
            OutboxLimits::default(),
        )
        .unwrap_or_else(|e| panic!("{e}"))
    };
    let first = open();
    first
        .append(vec![output("a"), lifecycle(4), telemetry("c")])
        .unwrap_or_default();
    first
        .note_start_job(JobId::new(4), LeaseEpoch::new(17))
        .unwrap_or_default();
    assert!(matches!(ack(&first, 1), AckOutcome::Acked { .. }));
    let instance = first.instance_id();
    let stream = first.stream();
    drop(first);

    let second = open();
    assert_eq!(second.instance_id(), instance);
    assert_eq!(second.stream().stream_id, stream.stream_id);
    assert_eq!(second.stream().generation, Generation::new(2));
    let position = second.position().unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(position.highest_seq, Some(Seq::new(3)));
    assert_eq!(position.acked_seq, Some(Seq::new(1)));
    assert_eq!(position.highest_lease_epoch, Some(LeaseEpoch::new(17)));
    assert_eq!(position.highest_job_id, Some(JobId::new(4)));
    let mut cursor = second.cursor(None);
    let batch = second.next_batch(&mut cursor).ok().flatten();
    assert_eq!(batch.map(|b| seqs(&b)), Some(vec![2, 3]));
    let next = second.append(vec![output("d")]).unwrap_or_default();
    assert_eq!(next, vec![Seq::new(4)], "sequence numbers are never reused");
}

#[test]
fn a_new_stream_carries_unsent_events_with_their_origin() {
    let store = store();
    store
        .append(vec![output("a"), lifecycle(2), telemetry("c")])
        .unwrap_or_default();
    assert!(matches!(ack(&store, 1), AckOutcome::Acked { .. }));
    let old = store.stream();
    let new = store.start_new_stream().unwrap_or_else(|e| panic!("{e}"));
    assert_ne!(new.stream_id, old.stream_id);
    assert_eq!(new.generation, Generation::new(1));
    let mut cursor = store.cursor(None);
    let batch = store
        .next_batch(&mut cursor)
        .ok()
        .flatten()
        .unwrap_or_else(|| panic!("no batch"));
    assert_eq!(batch.stream_id, new.stream_id);
    let moved: Vec<(u64, Option<StreamPosition>)> = batch
        .events
        .iter()
        .map(|e| (e.seq.get(), e.moved_from))
        .collect();
    assert_eq!(
        moved,
        vec![
            (
                1,
                Some(StreamPosition {
                    stream_id: old.stream_id,
                    seq: Seq::new(2)
                })
            ),
            (
                2,
                Some(StreamPosition {
                    stream_id: old.stream_id,
                    seq: Seq::new(3)
                })
            ),
        ]
    );
    // Moving again keeps the original position.
    store.start_new_stream().unwrap_or_else(|e| panic!("{e}"));
    let mut cursor = store.cursor(None);
    let again = store.next_batch(&mut cursor).ok().flatten();
    assert_eq!(
        again
            .and_then(|b| b.events[0].moved_from)
            .map(|p| p.stream_id),
        Some(old.stream_id)
    );
    assert_eq!(
        store.position().ok().and_then(|p| p.acked_seq),
        None,
        "a new stream starts unacknowledged"
    );
}
