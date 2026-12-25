//! Ingest of node events (protocol §6): every event is stored with its content hash,
//! deduplicated on `(node, stream_id, seq)`, and applied in its own savepoint, so an
//! event that cannot be read or applied is stored unapplied with its error and the
//! stream goes on. The cumulative ack covers every `seq` without a gap below it.

use std::collections::BTreeSet;

use qarig_protocol::domain::{JobState, Outcome, RuntimeId};
use qarig_protocol::ids::StreamId;
use qarig_protocol::node::limits::MAX_PATH_BYTES;
use qarig_protocol::node::{
    ArtifactKind, CollectItem, EventBatch, EventEnvelope, JobFinished, KnownEvent, NodeEvent,
    NodeInfo, ProcessEnd, SessionInfoEvent, StopReason,
};
use qarig_protocol::steps::truncate_text;
use qarig_protocol::usage::{BillingMode, RateLimitStatus, UsageSource};
use qarig_protocol::{Sha256Digest, canonical_json};
use rusqlite::{Connection, OptionalExtension, params};

use crate::core::{Core, Effects, Fail};
use crate::sched;
use crate::store::{self, AttemptCore, Ending};
use crate::util::{enum_str, i64_of, ms_of, now_ms, u64_of};

/// The result of ingesting a batch.
#[derive(Debug, Default)]
pub(crate) struct Ingested {
    /// The cumulative ack after the batch (0 if nothing can be acknowledged yet).
    pub acked: u64,
    /// A resent event differed from the stored one: the outbox was restored or reused.
    pub stale_stream: bool,
}

/// The hub's ack position for a stream.
pub(crate) fn acked_seq(conn: &Connection, node: &str, stream: &StreamId) -> Result<u64, Fail> {
    Ok(conn
        .query_row(
            "SELECT acked_seq FROM node_streams WHERE node = ?1 AND stream_id = ?2",
            params![node, stream.to_string()],
            |r| r.get::<_, i64>(0),
        )
        .optional()?
        .map_or(0, u64_of))
}

/// Stores and applies a batch in one transaction and returns the ack to send.
pub(crate) fn ingest(
    core: &Core,
    node: &str,
    compatible: bool,
    batch: &EventBatch,
) -> Result<Ingested, Fail> {
    let now = now_ms();
    let stream = batch.stream_id.to_string();
    core.write(|tx, fx| {
        let mut result = Ingested::default();
        let mut highest = 0u64;
        // Attempts whose usage changed: reconciled once the batch is applied.
        let mut usage_changed = BTreeSet::new();
        for envelope in &batch.events {
            let value = serde_json::to_value(&envelope.event)?;
            let sha = Sha256Digest::of(canonical_json(&value)).to_hex();
            let seq = envelope.seq.get();
            let existing: Option<String> = tx
                .query_row(
                    "SELECT event_sha256 FROM node_events WHERE node = ?1 AND stream_id = ?2 AND seq = ?3",
                    params![node, stream, i64_of(seq)],
                    |r| r.get(0),
                )
                .optional()?;
            if let Some(stored) = existing {
                if stored != sha {
                    result.stale_stream = true;
                    break;
                }
                continue;
            }
            highest = highest.max(seq);
            let moved_duplicate = match &envelope.moved_from {
                Some(origin) => tx
                    .query_row(
                        "SELECT 1 FROM node_events WHERE node = ?1 AND
                           ((stream_id = ?2 AND seq = ?3) OR (origin_stream_id = ?2 AND origin_seq = ?3))",
                        params![node, origin.stream_id.to_string(), i64_of(origin.seq.get())],
                        |_| Ok(()),
                    )
                    .optional()?
                    .is_some(),
                None => false,
            };
            let (applied, error) = if moved_duplicate || !compatible {
                (false, None)
            } else {
                apply_in_savepoint(core, tx, fx, node, envelope, now)?
            };
            if applied
                && error.is_none()
                && let Some(attempt) = usage_attempt(&envelope.event)
            {
                usage_changed.insert(attempt);
            }
            insert_event(tx, node, batch, envelope, &value, &sha, applied, error, now)?;
        }
        for (job, attempt) in usage_changed {
            reconcile_usage(tx, fx, node, job, attempt)?;
        }
        tx.execute(
            "UPDATE node_streams SET highest_seq = max(highest_seq, ?3), updated_at_ms = ?4
             WHERE node = ?1 AND stream_id = ?2",
            params![node, stream, i64_of(highest), now],
        )?;
        result.acked = advance_ack(tx, node, &stream)?;
        Ok(result)
    })
}

/// The attempt whose usage reconciliation an applied event may change
/// ([`crate::usage`]): its `usage`, `usage_totals`, `usage_summary` and `job_finished`,
/// and `dropped` markers of `usage` events.
fn usage_attempt(event: &NodeEvent) -> Option<(u64, u32)> {
    let NodeEvent::Known(event) = event else {
        return None;
    };
    match event {
        KnownEvent::Usage(e) => Some((e.job.get(), e.attempt.get())),
        KnownEvent::UsageTotals(e) => Some((e.job.get(), e.attempt.get())),
        KnownEvent::UsageSummary(e) => Some((e.job.get(), e.attempt.get())),
        KnownEvent::JobFinished(e) => Some((e.job.get(), e.attempt.get())),
        KnownEvent::Dropped(e) if e.original_kind == "usage" => {
            Some((e.job?.get(), e.attempt?.get()))
        }
        _ => None,
    }
}

/// Reconciles an attempt's usage in a savepoint: a failure is logged and leaves the
/// attempt as it was, without holding back the batch.
fn reconcile_usage(
    tx: &Connection,
    fx: &mut Effects,
    node: &str,
    job: u64,
    attempt: u32,
) -> Result<(), Fail> {
    tx.execute_batch("SAVEPOINT usage")?;
    match crate::usage::reconcile_attempt(tx, node, job, attempt) {
        Ok(changed) => {
            tx.execute_batch("RELEASE usage")?;
            if changed {
                fx.job(job);
            }
        }
        Err(e) => {
            tx.execute_batch("ROLLBACK TO usage; RELEASE usage")?;
            tracing::warn!(node, job, attempt, error = %e, "cannot reconcile the attempt's usage");
        }
    }
    Ok(())
}

/// Applies one event in a savepoint; a failure rolls back that event only.
fn apply_in_savepoint(
    core: &Core,
    tx: &Connection,
    fx: &mut Effects,
    node: &str,
    envelope: &EventEnvelope,
    now: i64,
) -> Result<(bool, Option<String>), Fail> {
    let (event, invalid_error) = match &envelope.event {
        NodeEvent::Known(event) => (Some(event), None),
        NodeEvent::Unknown(_) => return Ok((false, None)),
        NodeEvent::Invalid(invalid) => (None, Some(invalid.error.clone())),
    };
    let mut error = invalid_error;
    let mut applied = false;
    if let Some(event) = event {
        tx.execute_batch("SAVEPOINT event")?;
        let mut event_fx = Effects::default();
        match apply(core, tx, &mut event_fx, node, envelope, event, now) {
            Ok(changed) => {
                tx.execute_batch("RELEASE event")?;
                merge(fx, event_fx);
                applied = changed;
            }
            Err(e) => {
                tx.execute_batch("ROLLBACK TO event; RELEASE event")?;
                error = Some(e.to_string());
            }
        }
    }
    if let Some(problem) = &error {
        tracing::warn!(node, kind = envelope.event.kind(), error = %problem, "stored an event unapplied");
        if envelope.event.kind() == "job_finished" {
            fallback_finish(core, tx, fx, node, envelope, problem, now)?;
        }
    }
    Ok((applied, error))
}

fn merge(into: &mut Effects, from: Effects) {
    into.jobs.extend(from.jobs);
    into.nodes.extend(from.nodes);
    into.steps.extend(from.steps);
    into.frames.extend(from.frames);
    into.wake |= from.wake;
    into.kick |= from.kick;
}

/// A `job_finished` that could not be applied, but whose job, attempt and lease epoch can
/// be read, ends the attempt as `infra_error` (protocol §6.4).
fn fallback_finish(
    core: &Core,
    tx: &Connection,
    fx: &mut Effects,
    node: &str,
    envelope: &EventEnvelope,
    problem: &str,
    now: i64,
) -> Result<(), Fail> {
    let raw = serde_json::to_value(&envelope.event)?;
    let (Some(job), Some(attempt), Some(epoch)) = (
        raw.get("job").and_then(serde_json::Value::as_u64),
        raw.get("attempt").and_then(serde_json::Value::as_u64),
        raw.get("leaseEpoch").and_then(serde_json::Value::as_u64),
    ) else {
        return Ok(());
    };
    let Some(owned) = owned(tx, node, job, u32::try_from(attempt).unwrap_or(0), epoch)? else {
        return Ok(());
    };
    if !owned.is_live() {
        return Ok(());
    }
    tx.execute_batch("SAVEPOINT fallback")?;
    let mut event_fx = Effects::default();
    let result = finish_attempt(
        core,
        tx,
        &mut event_fx,
        &owned,
        Outcome::InfraError,
        &Ending {
            error: Some(format!(
                "the node's job_finished could not be applied: {problem}"
            )),
            ..Ending::default()
        },
        now,
    );
    match result {
        Ok(()) => {
            tx.execute_batch("RELEASE fallback")?;
            merge(fx, event_fx);
        }
        Err(e) => {
            tx.execute_batch("ROLLBACK TO fallback; RELEASE fallback")?;
            tracing::warn!(node, error = %e, "cannot end the attempt of an unreadable job_finished");
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn insert_event(
    tx: &Connection,
    node: &str,
    batch: &EventBatch,
    envelope: &EventEnvelope,
    value: &serde_json::Value,
    sha: &str,
    applied: bool,
    error: Option<String>,
    now: i64,
) -> Result<(), Fail> {
    let kind = envelope.event.kind().to_owned();
    let known = matches!(envelope.event, NodeEvent::Known(_))
        || (matches!(envelope.event, NodeEvent::Invalid(_))
            && KnownEvent::KINDS.contains(&kind.as_str()));
    let field = |name: &str| {
        value
            .get(name)
            .and_then(serde_json::Value::as_u64)
            .map(i64_of)
    };
    let attempt = field("attempt").or_else(|| {
        value
            .get("step")
            .and_then(|s| s.get("attempt"))
            .and_then(serde_json::Value::as_u64)
            .map(i64_of)
    });
    let keep_body = !applied
        || error.is_some()
        || !matches!(
            kind.as_str(),
            "step" | "usage" | "usage_totals" | "rate_limit" | "otel" | "turn_ended"
        );
    tx.execute(
        "INSERT INTO node_events (node, stream_id, seq, generation, kind, known, job, attempt, lease_epoch,
                                  node_time_ms, boot_id, received_at_ms, applied, error, event_sha256,
                                  origin_stream_id, origin_seq, body_json)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18)",
        params![
            node,
            batch.stream_id.to_string(),
            i64_of(envelope.seq.get()),
            batch.generation.get(),
            kind,
            i64::from(known),
            field("job"),
            attempt,
            field("leaseEpoch"),
            ms_of(&envelope.node_time),
            envelope.boot_id.as_str(),
            now,
            i64::from(applied && error.is_none()),
            error,
            sha,
            envelope.moved_from.map(|m| m.stream_id.to_string()),
            envelope.moved_from.map(|m| i64_of(m.seq.get())),
            keep_body.then(|| value.to_string()),
        ],
    )?;
    Ok(())
}

/// Raises the stream's ack over every `seq` that is stored or recorded as lost.
fn advance_ack(tx: &Connection, node: &str, stream: &str) -> Result<u64, Fail> {
    let mut acked: u64 = tx
        .query_row(
            "SELECT acked_seq FROM node_streams WHERE node = ?1 AND stream_id = ?2",
            params![node, stream],
            |r| r.get::<_, i64>(0),
        )
        .map(u64_of)?;
    let start = acked;
    loop {
        let next = acked + 1;
        let stored = tx
            .query_row(
                "SELECT 1 FROM node_events WHERE node = ?1 AND stream_id = ?2 AND seq = ?3",
                params![node, stream, i64_of(next)],
                |_| Ok(()),
            )
            .optional()?
            .is_some();
        if stored {
            acked = next;
            continue;
        }
        let gap_end: Option<i64> = tx
            .query_row(
                "SELECT max(to_seq) FROM node_stream_gaps WHERE node = ?1 AND stream_id = ?2 AND from_seq <= ?3 AND to_seq >= ?3",
                params![node, stream, i64_of(next)],
                |r| r.get(0),
            )
            .optional()?
            .flatten();
        match gap_end {
            Some(end) => acked = u64_of(end),
            None => break,
        }
    }
    if acked != start {
        tx.execute(
            "UPDATE node_streams SET acked_seq = ?3, highest_seq = max(highest_seq, ?3) WHERE node = ?1 AND stream_id = ?2",
            params![node, stream, i64_of(acked)],
        )?;
    }
    Ok(acked)
}

/// The attempt `(job, attempt, epoch)` if it is assigned to `node`.
fn owned(
    tx: &Connection,
    node: &str,
    job: u64,
    attempt: u32,
    epoch: u64,
) -> Result<Option<AttemptCore>, Fail> {
    Ok(store::attempt_by_epoch(tx, node, epoch)?.filter(|a| a.job == job && a.attempt == attempt))
}

/// Applies a known event. Returns whether it changed state.
fn apply(
    core: &Core,
    tx: &Connection,
    fx: &mut Effects,
    node: &str,
    envelope: &EventEnvelope,
    event: &KnownEvent,
    now: i64,
) -> Result<bool, Fail> {
    let node_time = ms_of(&envelope.node_time);
    let grace = core.config.hub.stop_grace_s;
    match event {
        KnownEvent::JobAccepted(e) => {
            let Some(a) = owned(tx, node, e.job.get(), e.attempt.get(), e.lease_epoch.get())?
            else {
                return Ok(false);
            };
            if !a.is_live() {
                // The job already ended (for example stopped before the node accepted it).
                fx.send(
                    node,
                    store::stop_job_frame(
                        a.job,
                        a.attempt,
                        a.lease_epoch,
                        StopReason::LeaseRevoked,
                        grace,
                    ),
                );
                return Ok(false);
            }
            if a.accepted {
                return Ok(false);
            }
            tx.execute(
                "UPDATE attempts SET accepted_at_ms = ?3,
                        phase = CASE WHEN phase = 'assigned' THEN 'launching' ELSE phase END
                 WHERE job = ?1 AND attempt = ?2",
                params![i64_of(a.job), a.attempt, now],
            )?;
            fx.job(a.job);
            Ok(true)
        }
        KnownEvent::JobRejected(e) => {
            let Some(a) = owned(tx, node, e.job.get(), e.attempt.get(), e.lease_epoch.get())?
            else {
                return Ok(false);
            };
            if !a.is_live() || a.accepted {
                return Ok(false);
            }
            tx.execute(
                "UPDATE attempts SET phase = 'rejected', reject_reason = ?3, reject_detail = ?4, ended_at_ms = ?5
                 WHERE job = ?1 AND attempt = ?2",
                params![i64_of(a.job), a.attempt, enum_str(&e.reason), e.detail, now],
            )?;
            store::release_leases(tx, a.job, a.attempt, "rejected", now)?;
            fx.nodes.insert(node.to_owned());
            fx.kick = true;
            let Some(job) = store::job(tx, a.job)? else {
                return Ok(true);
            };
            if job.attempts != a.attempt || job.state == JobState::Finished {
                return Ok(true);
            }
            if job.state == JobState::Stopping {
                // Stopped before the node accepted it: nothing ran.
                store::finish_job(tx, fx, job.id, Outcome::Stopped, &Ending::default(), now)?;
                return Ok(true);
            }
            store::set_job_state(tx, fx, job.id, JobState::Queued, now)?;
            fx.job(job.id);
            if e.reason.handling() == qarig_protocol::node::RejectHandling::ExcludeNode
                && !sched::any_eligible_node(core, tx, &job)?
            {
                let error = match &e.detail {
                    Some(detail) => format!("{}: {detail}", enum_str(&e.reason)),
                    None => enum_str(&e.reason),
                };
                store::finish_job(
                    tx,
                    fx,
                    job.id,
                    Outcome::InfraError,
                    &Ending {
                        error: Some(error),
                        ..Ending::default()
                    },
                    now,
                )?;
            }
            Ok(true)
        }
        KnownEvent::JobStarted(e) => {
            let Some(a) = owned(tx, node, e.job.get(), e.attempt.get(), e.lease_epoch.get())?
            else {
                return Ok(false);
            };
            if !a.is_live() {
                fx.send(
                    node,
                    store::stop_job_frame(
                        a.job,
                        a.attempt,
                        a.lease_epoch,
                        StopReason::LeaseRevoked,
                        grace,
                    ),
                );
                return Ok(false);
            }
            let quota_start = e
                .quota_start
                .as_ref()
                .map(serde_json::to_string)
                .transpose()?;
            tx.execute(
                "UPDATE attempts SET session_id = ?3, pid = ?4, process_start_time = ?5, runtime_version = ?6,
                        working_directory = ?7, node_started_at_ms = ?8,
                        accepted_at_ms = coalesce(accepted_at_ms, ?9),
                        quota_start_json = coalesce(?10, quota_start_json), git_commit = ?11,
                        phase = CASE WHEN phase IN ('assigned', 'launching') THEN 'running' ELSE phase END
                 WHERE job = ?1 AND attempt = ?2",
                params![
                    i64_of(a.job),
                    a.attempt,
                    e.session_id.as_ref().map(|s| s.as_str()),
                    e.process.pid,
                    i64_of(e.process.start_time),
                    e.runtime_version,
                    truncate_text(&e.working_directory, MAX_PATH_BYTES).0,
                    node_time,
                    now,
                    quota_start,
                    e.commit.as_deref().filter(|id| store::is_object_id(id))
                ],
            )?;
            let job = store::job(tx, a.job)?;
            if let Some(job) = &job
                && job.attempts == a.attempt
            {
                tx.execute(
                    "UPDATE jobs SET node_started_at_ms = ?2 WHERE id = ?1",
                    params![i64_of(job.id), node_time],
                )?;
                if job.state != JobState::Stopping {
                    store::set_job_state(tx, fx, job.id, JobState::Running, now)?;
                }
            }
            if let (Some(session), Some(job)) = (&e.session_id, &job) {
                let existed = has_session(tx, &a)?;
                // A `session_info` may have created the row: what it set stays, what
                // only job_started knows is added.
                tx.execute(
                    "INSERT INTO sessions (runtime, session_id, origin, node, job, attempt, cli_version, model,
                                           transcript_path, node_started_at_ms)
                     VALUES (?1, ?2, 'dispatched', ?3, ?4, ?5, ?6, ?7, ?8, ?9)
                     ON CONFLICT (runtime, session_id) DO UPDATE SET
                         cli_version = coalesce(sessions.cli_version, excluded.cli_version),
                         model = coalesce(sessions.model, excluded.model),
                         transcript_path = coalesce(sessions.transcript_path, excluded.transcript_path),
                         node_started_at_ms = coalesce(sessions.node_started_at_ms, excluded.node_started_at_ms)
                     WHERE sessions.job = excluded.job AND sessions.attempt = excluded.attempt",
                    params![
                        job.runtime,
                        session.as_str(),
                        node,
                        i64_of(a.job),
                        a.attempt,
                        e.runtime_version,
                        e.model,
                        e.transcript_path,
                        node_time
                    ],
                )?;
                if !existed && apply_pending_session_info(tx, &a)? {
                    store::account_known(tx, a.job, a.attempt)?;
                }
            }
            fx.job(a.job);
            Ok(true)
        }
        KnownEvent::Step(e) => {
            let attempt = e.step.attempt.get();
            let Some(a) = owned(tx, node, e.job.get(), attempt, e.lease_epoch.get())? else {
                return Ok(false);
            };
            let payload = serde_json::to_string(&e.step.payload)?;
            let turn = match &e.step.turn_id {
                Some(turn_id) => turn_row(tx, a.job, a.attempt, turn_id.as_str())?,
                None => None,
            };
            let inserted = tx.execute(
                "INSERT INTO steps (job, attempt, seq, turn, kind, node_time_ms, received_at_ms, source_offset,
                                    source_length, parser_version, truncated, payload_json, parent_call_id)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)
                 ON CONFLICT (job, attempt, seq) DO NOTHING",
                params![
                    i64_of(a.job),
                    a.attempt,
                    i64_of(e.step.seq),
                    turn,
                    e.step.payload.kind().as_str(),
                    ms_of(&e.step.node_time),
                    now,
                    e.step.source.map(|s| i64_of(s.offset)),
                    e.step.source.map(|s| i64_of(s.length)),
                    e.step.parser_version,
                    i64::from(e.step.truncated),
                    payload,
                    e.step.parent_call_id
                ],
            )?;
            if inserted == 0 {
                return Ok(false);
            }
            tx.execute(
                "UPDATE jobs SET node_last_activity_ms = max(coalesce(node_last_activity_ms, 0), ?3),
                        quiet_since_ms = NULL
                 WHERE id = ?1 AND attempts = ?2 AND state <> 'finished'",
                params![i64_of(a.job), a.attempt, ms_of(&e.step.node_time)],
            )?;
            fx.steps.push((a.job, a.attempt, e.step.seq));
            fx.job(a.job);
            Ok(true)
        }
        KnownEvent::Usage(e) => {
            let Some(a) = owned(tx, node, e.job.get(), e.attempt.get(), e.lease_epoch.get())?
            else {
                return Ok(false);
            };
            let r = &e.record;
            let role = usage_role(r.source, r.request_id_derived, &job_runtime(tx, a.job)?);
            tx.execute(
                "INSERT INTO usage_requests (source, request_id, role, job, attempt, node, session_id, turn_id,
                                             node_at_ms, model_requested, model_served, input_uncached, cache_read,
                                             cache_write, output, reasoning, raw_usage_json, received_at_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18)
                 ON CONFLICT (source, request_id) DO NOTHING",
                params![
                    enum_str(&r.source),
                    r.request_id,
                    role,
                    i64_of(a.job),
                    a.attempt,
                    node,
                    r.session_id.as_ref().map(|s| s.as_str()),
                    r.turn_id.as_ref().map(|t| t.as_str()),
                    r.at.as_ref().map_or(node_time, ms_of),
                    r.model_requested,
                    r.model_served,
                    i64_of(r.tokens.input_uncached),
                    i64_of(r.tokens.cache_read),
                    i64_of(r.tokens.cache_write),
                    i64_of(r.tokens.output),
                    r.tokens.reasoning.map(i64_of),
                    r.raw_usage_json.to_string(),
                    now
                ],
            )?;
            fx.job(a.job);
            Ok(true)
        }
        KnownEvent::UsageTotals(e) => {
            let Some(a) = owned(tx, node, e.job.get(), e.attempt.get(), e.lease_epoch.get())?
            else {
                return Ok(false);
            };
            let runtime = job_runtime(tx, a.job)?;
            let t = &e.totals;
            tx.execute(
                "INSERT INTO usage_totals (job, attempt, runtime, session_id, node_at_ms, input_uncached, cache_read,
                                           cache_write, output, reasoning, raw_usage_json, received_at_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
                params![
                    i64_of(a.job),
                    a.attempt,
                    runtime,
                    t.session_id.as_ref().map(|s| s.as_str()),
                    node_time,
                    i64_of(t.tokens.input_uncached),
                    i64_of(t.tokens.cache_read),
                    i64_of(t.tokens.cache_write),
                    i64_of(t.tokens.output),
                    t.tokens.reasoning.map(i64_of),
                    t.raw_usage_json.to_string(),
                    now
                ],
            )?;
            fx.job(a.job);
            Ok(true)
        }
        KnownEvent::RateLimit(e) => {
            let attempt = match (e.job, e.attempt, e.lease_epoch) {
                (Some(job), Some(attempt), Some(epoch)) => {
                    owned(tx, node, job.get(), attempt.get(), epoch.get())?
                }
                _ => None,
            };
            let s = &e.snapshot;
            tx.execute(
                "INSERT INTO rate_limits (node, runtime, limit_id, plan, window_minutes, used, limit_units,
                                          used_percent, resets_at_ms, node_observed_at_ms, received_at_ms, job, attempt,
                                          status, has_credits, unlimited_credits, spend_limit_reached, main_limit)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18)",
                params![
                    node,
                    s.runtime.to_string(),
                    s.limit_id,
                    s.plan,
                    s.window_minutes,
                    s.used.map(i64_of),
                    s.limit.map(i64_of),
                    s.used_percent,
                    s.resets_at.as_ref().map(ms_of),
                    ms_of(&s.observed_at),
                    now,
                    attempt.as_ref().map(|a| i64_of(a.job)),
                    attempt.as_ref().map(|a| a.attempt),
                    // A status of a later version is not stored (the column's CHECK).
                    s.status
                        .filter(|status| *status != RateLimitStatus::Unknown)
                        .map(|status| enum_str(&status)),
                    s.credits.map(|c| c.has_credits),
                    s.credits.map(|c| c.unlimited),
                    s.spend_limit_reached,
                    s.main
                ],
            )?;
            // Before the next heartbeat says so: the job this comes with may have used the
            // quota up, and its end lets the next one start.
            if core
                .live()
                .get_mut(node)
                .is_some_and(|live| live.take_rate_limit(s))
            {
                fx.nodes.insert(node.to_owned());
                fx.kick = true;
            }
            Ok(true)
        }
        KnownEvent::Otel(e) => {
            // Records that name an attempt belong to it; an attempt this node does not run
            // changes nothing. Records without one are the node's own (unattributed).
            let attempt = match (e.job, e.attempt, e.lease_epoch) {
                (Some(job), Some(attempt), Some(epoch)) => {
                    match owned(tx, node, job.get(), attempt.get(), epoch.get())? {
                        Some(a) => Some(a),
                        None => return Ok(false),
                    }
                }
                _ => None,
            };
            let signal = enum_str(&e.signal);
            for record in &e.records {
                let mut body = serde_json::Map::new();
                if let Some(value) = &record.value {
                    body.insert("value".to_owned(), serde_json::Value::Number(value.clone()));
                }
                if let Some(content) = &record.body {
                    body.insert("body".to_owned(), content.clone());
                }
                tx.execute(
                    "INSERT INTO otel_events (job, attempt, node, signal, name, node_at_ms, attributes_json, body_json,
                                              received_at_ms)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                    params![
                        attempt.as_ref().map(|a| i64_of(a.job)),
                        attempt.as_ref().map(|a| a.attempt),
                        node,
                        signal,
                        record.name,
                        record.time.as_ref().map_or(node_time, ms_of),
                        serde_json::Value::Object(record.attributes.clone()).to_string(),
                        (!body.is_empty()).then(|| serde_json::Value::Object(body).to_string()),
                        now
                    ],
                )?;
            }
            Ok(true)
        }
        KnownEvent::Artifact(e) => {
            let Some(a) = owned(tx, node, e.job.get(), e.attempt.get(), e.lease_epoch.get())?
            else {
                return Ok(false);
            };
            tx.execute(
                "INSERT INTO artifacts (job, attempt, node, kind, name, sha256, size, media_type, created_at_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
                 ON CONFLICT (job, attempt, kind, name, sha256) DO NOTHING",
                params![
                    i64_of(a.job),
                    a.attempt,
                    node,
                    enum_str(&e.artifact_kind),
                    e.name.as_str(),
                    e.blob.sha256.to_hex(),
                    i64_of(e.blob.size),
                    e.blob.media_type,
                    now
                ],
            )?;
            if e.artifact_kind == ArtifactKind::File {
                fx.job(a.job);
            }
            Ok(true)
        }
        KnownEvent::JobFinished(e) => {
            let Some(a) = owned(tx, node, e.job.get(), e.attempt.get(), e.lease_epoch.get())?
            else {
                return Ok(false);
            };
            // The process ran: ask for its files (protocol §8.2); the items the node's
            // version does not define are left out when the frame is sent.
            let started = e
                .exit
                .as_ref()
                .is_none_or(|exit| exit.end != ProcessEnd::NotStarted);
            if started {
                fx.send(
                    node,
                    store::collect_frame(
                        a.job,
                        a.attempt,
                        a.lease_epoch,
                        CollectItem::ALL.to_vec(),
                    ),
                );
            }
            if !a.is_live() {
                // The hub already decided this attempt's end (for example `lost`): record
                // the node's report on the attempt only.
                record_report(tx, &a, e, node_time)?;
                fx.job(a.job);
                return Ok(true);
            }
            let mut outcome = e.outcome;
            if outcome == Outcome::Stopped && stopped_for_timeout(tx, a.job)? {
                outcome = Outcome::Timeout;
            }
            record_report(tx, &a, e, node_time)?;
            if !e.tree_gone {
                tracing::warn!(
                    node,
                    job = a.job,
                    "the node could not end the attempt's process tree"
                );
                store::log_event(
                    tx,
                    "attempt",
                    &format!("{}/{}", a.job, a.attempt),
                    "tree_not_gone",
                    None,
                    now,
                )?;
            }
            let ending = Ending {
                verdict: e.verdict.as_ref().map(|v| v.verdict),
                verdict_summary: e.verdict.as_ref().map(|v| v.summary.clone()),
                error: e.error.clone(),
            };
            finish_attempt(core, tx, fx, &a, outcome, &ending, now)?;
            Ok(true)
        }
        KnownEvent::Notice(e) => {
            tracing::info!(node, code = %e.code, level = ?e.level, "node notice");
            Ok(true)
        }
        KnownEvent::Dropped(_) => Ok(true),
        KnownEvent::TurnEnded(e) => {
            let Some(a) = owned(tx, node, e.job.get(), e.attempt.get(), e.lease_epoch.get())?
            else {
                return Ok(false);
            };
            let Some(turn_id) = &e.turn_id else {
                return Ok(true);
            };
            let Some(turn) = turn_row(tx, a.job, a.attempt, turn_id.as_str())? else {
                return Ok(false);
            };
            tx.execute(
                "UPDATE turns SET status = ?2, error = ?3, node_ended_at_ms = ?4 WHERE id = ?1",
                params![turn, enum_str(&e.status), e.error, node_time],
            )?;
            Ok(true)
        }
        KnownEvent::SessionInfo(e) => {
            let Some(a) = owned(tx, node, e.job.get(), e.attempt.get(), e.lease_epoch.get())?
            else {
                return Ok(false);
            };
            // Facts about the attempt: recorded also when the hub already ended it.
            apply_session_info(tx, node, &a, e)?;
            fx.job(a.job);
            Ok(true)
        }
        KnownEvent::CheckResult(e) => {
            // Also of an attempt the hub already ended: what was found out counts.
            let Some(a) = owned(tx, node, e.job.get(), e.attempt.get(), e.lease_epoch.get())?
            else {
                return Ok(false);
            };
            let new = crate::reports::store_result(tx, e, node_time, now)?;
            if new {
                fx.job(a.job);
            }
            Ok(new)
        }
        KnownEvent::Question(e) => {
            let Some(a) = owned(tx, node, e.job.get(), e.attempt.get(), e.lease_epoch.get())?
            else {
                return Ok(false);
            };
            let new = crate::messages::store_question(tx, fx, e, a.is_live(), now)?;
            if new {
                fx.job(a.job);
            }
            Ok(new)
        }
        KnownEvent::QuestionAnswered(e) => {
            let Some(a) = owned(tx, node, e.job.get(), e.attempt.get(), e.lease_epoch.get())?
            else {
                return Ok(false);
            };
            let new = crate::messages::question_answered(tx, e, now)?;
            if new {
                fx.job(a.job);
            }
            Ok(new)
        }
        KnownEvent::MessageResult(e) => {
            if owned(tx, node, e.job.get(), e.attempt.get(), e.lease_epoch.get())?.is_none() {
                return Ok(false);
            }
            crate::messages::message_result(tx, e, now)
        }
        KnownEvent::UsageSummary(e) => {
            let Some(a) = owned(tx, node, e.job.get(), e.attempt.get(), e.lease_epoch.get())?
            else {
                return Ok(false);
            };
            tx.execute(
                "INSERT INTO usage_sources (job, attempt, source, records, dropped, received_at_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                 ON CONFLICT (job, attempt, source) DO UPDATE SET
                     records = excluded.records, dropped = excluded.dropped,
                     received_at_ms = excluded.received_at_ms",
                params![
                    i64_of(a.job),
                    a.attempt,
                    enum_str(&e.source),
                    i64_of(e.records),
                    i64_of(e.dropped),
                    now
                ],
            )?;
            fx.job(a.job);
            Ok(true)
        }
        _ => Ok(false),
    }
}

/// The runtime of a job, as configured in its definition (`jobs.runtime`).
fn job_runtime(tx: &Connection, job: u64) -> Result<String, Fail> {
    Ok(tx.query_row(
        "SELECT runtime FROM jobs WHERE id = ?1",
        [i64_of(job)],
        |r| r.get(0),
    )?)
}

/// How a usage record counts when it is stored (data model §4, ADR 0023): every source is
/// the usage of record except telemetry, which is for Claude Code only, and only when the
/// vendor gave the request id; Codex telemetry is `auxiliary` until reconciliation
/// matches it to a rollout record ([`crate::usage`]).
fn usage_role(source: UsageSource, request_id_derived: bool, runtime: &str) -> &'static str {
    match source {
        UsageSource::Otel
            if runtime.parse::<RuntimeId>().ok() == Some(RuntimeId::ClaudeCode)
                && !request_id_derived =>
        {
            "authoritative"
        }
        UsageSource::Otel => "auxiliary",
        _ => "authoritative",
    }
}

/// Applies `session_info` to the attempt and its session: later non-null fields replace
/// earlier ones. The session row is created if `job_started` did not create it (it had no
/// session id yet). Without a session id and before the row exists, the event's session
/// fields wait in its stored body (`node_events`) and are applied when the row is created
/// ([`apply_pending_session_info`]). An account HMAC updates the concurrent job counts
/// ([`store::account_known`]).
fn apply_session_info(
    tx: &Connection,
    node: &str,
    a: &AttemptCore,
    e: &SessionInfoEvent,
) -> Result<(), Fail> {
    let fingerprint_json = e
        .env_fingerprint_json
        .as_ref()
        .map(|parts| serde_json::Value::Object(parts.clone()).to_string());
    tx.execute(
        "UPDATE attempts SET session_id = coalesce(?3, session_id),
                env_fingerprint = coalesce(?4, env_fingerprint),
                env_fingerprint_json = coalesce(?5, env_fingerprint_json)
         WHERE job = ?1 AND attempt = ?2",
        params![
            i64_of(a.job),
            a.attempt,
            e.session_id.as_ref().map(|s| s.as_str()),
            e.env_fingerprint.map(|d| d.to_hex()),
            fingerprint_json
        ],
    )?;
    let mut account = e.account_hmac.is_some();
    if let Some(session) = &e.session_id {
        let existed = has_session(tx, a)?;
        tx.execute(
            "INSERT INTO sessions (runtime, session_id, origin, node, job, attempt, node_started_at_ms)
             VALUES ((SELECT runtime FROM jobs WHERE id = ?3), ?1, 'dispatched', ?2, ?3, ?4,
                     (SELECT node_started_at_ms FROM attempts WHERE job = ?3 AND attempt = ?4))
             ON CONFLICT (runtime, session_id) DO NOTHING",
            params![session.as_str(), node, i64_of(a.job), a.attempt],
        )?;
        // Earlier events first, so that this one's fields win.
        if !existed {
            account |= apply_pending_session_info(tx, a)?;
        }
    }
    update_session(tx, a, e)?;
    if account {
        store::account_known(tx, a.job, a.attempt)?;
    }
    Ok(())
}

/// Sets the session fields `e` carries on the attempt's session row, if there is one.
fn update_session(tx: &Connection, a: &AttemptCore, e: &SessionInfoEvent) -> Result<(), Fail> {
    // A billing mode of a later version is not stored (the column's CHECK).
    let billing = e
        .billing_mode
        .filter(|mode| *mode != BillingMode::Unknown)
        .map(|mode| enum_str(&mode));
    tx.execute(
        "UPDATE sessions SET cli_version = coalesce(?3, cli_version), model = coalesce(?4, model),
                billing_mode = coalesce(?5, billing_mode), account_hmac = coalesce(?6, account_hmac)
         WHERE job = ?1 AND attempt = ?2",
        params![
            i64_of(a.job),
            a.attempt,
            e.cli_version,
            e.model,
            billing,
            e.account_hmac.map(|hmac| hmac.to_hex())
        ],
    )?;
    Ok(())
}

/// Whether the attempt has a session row.
fn has_session(tx: &Connection, a: &AttemptCore) -> Result<bool, Fail> {
    Ok(tx
        .query_row(
            "SELECT 1 FROM sessions WHERE job = ?1 AND attempt = ?2",
            params![i64_of(a.job), a.attempt],
            |_| Ok(()),
        )
        .optional()?
        .is_some())
}

/// Applies, in the order they arrived, the `session_info` events of the attempt that came
/// before its session row existed (their session fields had nowhere to go). Returns
/// whether one carried an account HMAC.
fn apply_pending_session_info(tx: &Connection, a: &AttemptCore) -> Result<bool, Fail> {
    let bodies: Vec<String> = {
        let mut select = tx.prepare(
            "SELECT body_json FROM node_events
              WHERE job = ?1 AND attempt = ?2 AND lease_epoch = ?3 AND kind = 'session_info'
                AND applied = 1 AND body_json IS NOT NULL
              ORDER BY id",
        )?;
        select
            .query_map(
                params![i64_of(a.job), a.attempt, i64_of(a.lease_epoch)],
                |r| r.get(0),
            )?
            .collect::<Result<_, _>>()?
    };
    let mut account = false;
    for body in bodies {
        if let Ok(KnownEvent::SessionInfo(e)) = serde_json::from_str::<KnownEvent>(&body) {
            account |= e.account_hmac.is_some();
            update_session(tx, a, &e)?;
        }
    }
    Ok(account)
}

/// Whether the job's latest stop request was the hub's own timeout.
fn stopped_for_timeout(tx: &Connection, job: u64) -> Result<bool, Fail> {
    Ok(tx
        .query_row(
            "SELECT reason_code FROM stop_requests WHERE job = ?1 ORDER BY id DESC LIMIT 1",
            [i64_of(job)],
            |r| r.get::<_, String>(0),
        )
        .optional()?
        .is_some_and(|code| code == "timeout"))
}

/// Records what the node reported in `job_finished` on the attempt.
fn record_report(
    tx: &Connection,
    a: &AttemptCore,
    e: &JobFinished,
    node_time: i64,
) -> Result<(), Fail> {
    let quota_end = e
        .quota_end
        .as_ref()
        .map(serde_json::to_string)
        .transpose()?;
    let checks = (!e.checks.is_empty())
        .then(|| serde_json::to_string(&e.checks))
        .transpose()?;
    tx.execute(
        "UPDATE attempts SET node_outcome = ?3, tree_gone = ?4, verdict = ?5, verdict_summary = ?6, exit_code = ?7,
                exit_signal = ?8, process_end = ?9, error = ?10, stop_requested = ?11, duration_ms = ?12,
                node_ended_at_ms = ?13, quota_end_json = coalesce(?14, quota_end_json), checks_json = ?15
         WHERE job = ?1 AND attempt = ?2",
        params![
            i64_of(a.job),
            a.attempt,
            enum_str(&e.outcome),
            i64::from(e.tree_gone),
            e.verdict.as_ref().map(|v| enum_str(&v.verdict)),
            e.verdict.as_ref().map(|v| v.summary.clone()),
            e.exit.as_ref().and_then(|x| x.code),
            e.exit.as_ref().and_then(|x| x.signal.clone()),
            e.exit.as_ref().map(|x| enum_str(&x.end)),
            e.error,
            i64::from(e.stop_requested),
            e.duration_ms.map(i64_of),
            node_time,
            quota_end,
            checks
        ],
    )?;
    tx.execute(
        "UPDATE sessions SET node_ended_at_ms = ?3 WHERE job = ?1 AND attempt = ?2",
        params![i64_of(a.job), a.attempt, node_time],
    )?;
    Ok(())
}

/// Ends a live attempt with the hub's decided outcome; finishes the job if the attempt
/// is its current one.
fn finish_attempt(
    _core: &Core,
    tx: &Connection,
    fx: &mut Effects,
    a: &AttemptCore,
    outcome: Outcome,
    ending: &Ending,
    now: i64,
) -> Result<(), Fail> {
    tx.execute(
        "UPDATE attempts SET phase = 'ended', outcome = ?3, ended_at_ms = ?4,
                error = coalesce(error, ?5)
         WHERE job = ?1 AND attempt = ?2",
        params![
            i64_of(a.job),
            a.attempt,
            enum_str(&outcome),
            now,
            ending.error
        ],
    )?;
    let reason = if outcome == Outcome::Stopped {
        "stopped"
    } else {
        "finished"
    };
    store::release_leases(tx, a.job, a.attempt, reason, now)?;
    store::record_concurrent_jobs(tx, a.job, a.attempt)?;
    if let Some(job) = store::job(tx, a.job)?
        && job.attempts == a.attempt
    {
        store::finish_job(tx, fx, job.id, outcome, ending, now)?;
        crate::reports::job_ended(tx, job.id, a.attempt)?;
    }
    fx.job(a.job);
    fx.nodes.insert(a.node.clone());
    fx.kick = true;
    Ok(())
}

/// The `turns` row of a turn id in the attempt's session, created if missing. `None`
/// when the attempt has no session yet.
fn turn_row(tx: &Connection, job: u64, attempt: u32, turn_id: &str) -> Result<Option<i64>, Fail> {
    let session: Option<i64> = tx
        .query_row(
            "SELECT id FROM sessions WHERE job = ?1 AND attempt = ?2 ORDER BY id LIMIT 1",
            params![i64_of(job), attempt],
            |r| r.get(0),
        )
        .optional()?;
    let Some(session) = session else {
        return Ok(None);
    };
    if let Some(id) = tx
        .query_row(
            "SELECT id FROM turns WHERE session = ?1 AND turn_id = ?2",
            params![session, turn_id],
            |r| r.get::<_, i64>(0),
        )
        .optional()?
    {
        return Ok(Some(id));
    }
    let id = tx.query_row(
        "INSERT INTO turns (session, turn_index, turn_id)
         VALUES (?1, (SELECT coalesce(max(turn_index), 0) + 1 FROM turns WHERE session = ?1), ?2)
         RETURNING id",
        params![session, turn_id],
        |r| r.get(0),
    )?;
    Ok(Some(id))
}

/// Records a node's information; a change adds a `node_snapshots` row.
pub(crate) fn store_info(
    tx: &Connection,
    fx: &mut Effects,
    node: &str,
    info: &NodeInfo,
    now: i64,
) -> Result<(), Fail> {
    let json = serde_json::to_value(info)?;
    let current: Option<String> = tx
        .query_row("SELECT info_json FROM nodes WHERE name = ?1", [node], |r| {
            r.get(0)
        })
        .optional()?
        .flatten();
    let unchanged = current
        .and_then(|c| serde_json::from_str::<serde_json::Value>(&c).ok())
        .is_some_and(|c| c == json);
    if unchanged {
        return Ok(());
    }
    tx.execute(
        "UPDATE nodes SET info_json = ?2 WHERE name = ?1",
        params![node, json.to_string()],
    )?;
    tx.execute(
        "INSERT INTO node_snapshots (node, taken_at_ms, software_version, os_platform, os_name, os_version, arch,
                                     interactive_session, info_json)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        params![
            node,
            now,
            info.software.version,
            info.os.platform.as_ref().map(enum_str),
            info.os.name,
            info.os.version,
            info.os.arch,
            info.interactive_session.map(i64::from),
            json.to_string()
        ],
    )?;
    fx.nodes.insert(node.to_owned());
    fx.kick = true;
    Ok(())
}
