//! Reconciliation of the attempts a node reports with the hub's records (protocol
//! §7.2). Runs once the backlog of a new connection is applied (with the attempts from
//! `authenticate`), and on every heartbeat after that. Commands are re-sent only on a new
//! connection: within one connection the WebSocket delivers every command. A new
//! connection also re-sends `collect` for attempt files that have not arrived, while the
//! hub has room for them.

use std::collections::{HashMap, HashSet};

use qarig_protocol::domain::JobState;
use qarig_protocol::node::{AttemptPhase, CollectItem, RunningAttempt, StopReason};
use rusqlite::{Connection, params};

use crate::blobs;
use crate::core::{Core, Effects, Fail};
use crate::messages;
use crate::sched;
use crate::store::{self, AttemptCore};
use crate::util::{i64_of, now_ms};

/// Compares the attempts `node` reports with the hub's and acts on the differences.
pub(crate) fn reconcile(
    core: &Core,
    node: &str,
    conn_id: u64,
    running: &[RunningAttempt],
    new_connection: bool,
) -> Result<(), Fail> {
    let now = now_ms();
    let grace = core.config.hub.stop_grace_s;
    let facts = {
        let live = core.live();
        let entry = live.get(node);
        let conn = entry
            .and_then(|n| n.conn.as_ref())
            .filter(|c| c.id == conn_id);
        ConnFacts {
            lost_state_sign: conn.is_some_and(|c| c.lost_state_sign),
            highest_lease_epoch: conn.map_or(0, |c| c.highest_lease_epoch),
            reconciled_at_ms: entry.map_or(0, |n| n.reconciled_at_ms),
            node_now: sched::NodeNow::Connected,
        }
    };
    let (already_revoked, protocol): (HashSet<u64>, _) = core
        .live()
        .get(node)
        .and_then(|n| n.conn.as_ref())
        .filter(|c| c.id == conn_id)
        .map(|c| (c.revoked_sent.clone(), c.protocol))
        .unwrap_or_default();
    // Only the items the connection's version defines (protocol §5.1).
    let collect_items: Vec<CollectItem> = CollectItem::ALL
        .into_iter()
        .filter(|item| protocol.is_some_and(|v| item.introduced_in() <= v))
        .collect();
    let revoked = core.write(|tx, fx| {
        // A node the hub still waits to reconcile with showed lost state at an earlier
        // connection: that stays a sign of lost state until the hub has reconciled with it,
        // with the highest lease epoch that connection reported, also when it reconnected
        // before its backlog was in and its new `authenticate` shows nothing new. The same
        // holds for a node that is waited for because another one showed the loss, or
        // because the hub was started with `--after-restore`.
        let pending = store::reconcile_pending(tx)?;
        // The jobs that may have run without the hub's records saying so.
        let restored = if !pending.is_empty() && store::may_have_run(tx)?.includes(node) {
            // Only this node can have answered an attempt assigned to it. Had it done so since
            // the backup, the hub would have acknowledged that, and the node shows the loss.
            store::restore_cutoff(tx)?
        } else {
            None
        };
        let facts = match pending.into_iter().find(|p| p.node == node) {
            Some(pending) => ConnFacts {
                lost_state_sign: true,
                highest_lease_epoch: facts.highest_lease_epoch.max(pending.highest_lease_epoch),
                ..facts
            },
            None => facts,
        };
        let mut revoked = Vec::new();
        let reported: HashMap<u64, &RunningAttempt> =
            running.iter().map(|r| (r.lease_epoch.get(), r)).collect();
        let hub_live = store::live_attempts(tx, node)?;
        let mut matched = HashSet::new();
        for h in &hub_live {
            match reported
                .get(&h.lease_epoch)
                .filter(|r| r.job.get() == h.job && r.attempt.get() == h.attempt)
            {
                None => {
                    let restored = restored.is_some_and(|cutoff| h.job <= cutoff);
                    not_reported(
                        tx,
                        fx,
                        node,
                        h,
                        new_connection,
                        restored,
                        core.config.hub.question_wait_s,
                        now,
                    )?;
                }
                Some(r) => {
                    matched.insert(h.lease_epoch);
                    adopt_phase(tx, fx, h, r, now)?;
                    if new_connection && h.phase == "stopping" && !r.stop_requested {
                        fx.send(
                            node,
                            store::stop_job_frame(
                                h.job,
                                h.attempt,
                                h.lease_epoch,
                                StopReason::Requested,
                                grace,
                            ),
                        );
                    }
                }
            }
        }
        for r in running {
            let epoch = r.lease_epoch.get();
            if matched.contains(&epoch) || r.phase == AttemptPhase::Ended {
                continue;
            }
            let known = store::attempt_by_epoch(tx, node, epoch)?;
            let adopted = known.is_none() && adopt(core, tx, fx, node, r, &facts, now)?;
            if !adopted && !already_revoked.contains(&epoch) {
                fx.send(
                    node,
                    store::stop_job_frame(
                        r.job.get(),
                        r.attempt.get(),
                        epoch,
                        StopReason::LeaseRevoked,
                        grace,
                    ),
                );
                revoked.push(epoch);
            }
        }
        if new_connection {
            // Commands are not queued: ask again for the files that have not arrived
            // (the hub may have stopped before it sent `collect`, or the node before it
            // uploaded).
            messages::connection_replaced(tx, node, now)?;
            blobs::collect_missing(core, tx, fx, node, &collect_items, now)?;
        }
        Ok(revoked)
    })?;
    {
        let mut live = core.live();
        let entry = live.entry(node.to_owned()).or_default();
        entry.reconciled_at_ms = now_ms();
        if let Some(conn) = entry.conn.as_mut().filter(|c| c.id == conn_id) {
            conn.revoked_sent.extend(revoked);
        }
    }
    // Jobs this node rejected with `stale_epoch` may be assigned again now.
    core.kick.notify_one();
    Ok(())
}

#[expect(clippy::too_many_arguments, reason = "one caller, one place")]
/// The hub has a live attempt the node does not report. `restored`: the hub is reconciling
/// after a restore from a backup and the job is from before it.
fn not_reported(
    tx: &Connection,
    fx: &mut Effects,
    node: &str,
    h: &AttemptCore,
    new_connection: bool,
    restored: bool,
    question_wait_s: u32,
    now: i64,
) -> Result<(), Fail> {
    if restored && new_connection {
        // The node may have rejected the attempt since the backup, and another node run the
        // job, or have run it itself and forgotten it: never sent again.
        return store::end_attempt_unreported(tx, fx, h, store::Unreported::HubRestored, now);
    }
    if h.phase == "assigned" {
        // Never accepted: on a new connection `start_job` was lost with the old one.
        if new_connection && let Some(job) = store::job(tx, h.job)? {
            fx.send(
                node,
                store::start_job_frame(tx, &job, h.attempt, h.lease_epoch, question_wait_s)?,
            );
        }
        return Ok(());
    }
    // Launching, running or stopping: the node would have reported its end, so the
    // attempt is lost; a stop before the node accepted ends as stopped.
    store::end_attempt_unreported(tx, fx, h, store::Unreported::NodeReportedNothing, now)
}

/// The node is further along than the hub's records: adopt its phase.
fn adopt_phase(
    tx: &Connection,
    fx: &mut Effects,
    h: &AttemptCore,
    r: &RunningAttempt,
    now: i64,
) -> Result<(), Fail> {
    let to = match r.phase {
        AttemptPhase::Launching if h.phase == "assigned" => "launching",
        AttemptPhase::Running if matches!(h.phase.as_str(), "assigned" | "launching") => "running",
        _ => return Ok(()),
    };
    tx.execute(
        "UPDATE attempts SET phase = ?3, accepted_at_ms = coalesce(accepted_at_ms, ?4) WHERE job = ?1 AND attempt = ?2",
        params![i64_of(h.job), h.attempt, to, now],
    )?;
    if to == "running"
        && let Some(job) = store::job(tx, h.job)?
        && job.attempts == h.attempt
        && job.state != JobState::Stopping
    {
        store::set_job_state(tx, fx, h.job, JobState::Running, now)?;
    }
    fx.job(h.job);
    Ok(())
}

/// What reconciliation needs to know about the connection the reported attempts came
/// from, and about the node, to decide whether it may adopt an attempt it does not know.
#[derive(Debug, Clone, Copy)]
pub(crate) struct ConnFacts {
    /// This connection's `authenticate` showed lost state or a changed node instance, or
    /// the node showed lost state earlier and the hub has not reconciled with it since.
    pub(crate) lost_state_sign: bool,
    /// The `highestLeaseEpoch` of this connection's `authenticate` (at least the one
    /// stored when the node showed lost state, while the hub waits to reconcile with it).
    pub(crate) highest_lease_epoch: u64,
    /// When the hub last reconciled with the node before this pass (hub clock).
    pub(crate) reconciled_at_ms: i64,
    /// Whether the attempts come from a connected node, or from the `authenticate` of a
    /// node that showed lost state and is now gone ([`sched::NodeNow`]).
    pub(crate) node_now: sched::NodeNow,
}

/// Adopts an attempt the hub does not know (after a restore in which its job was still
/// queued) when all of these hold (protocol §7.2, ADRs 0019, 0022 and 0024):
///
/// - its job exists, is unfinished and has no other live attempt, and its number is
///   free;
/// - it is an attempt of this job, by the job's key ([`RunningAttempt::job_key`]): the hub
///   gives out numbers again that were in use between the backup and the restore, and the
///   node may run the job that had the number then. An attempt reported without a key passes
///   when the job is not newer than the last restore ([`store::restore_cutoff`]);
/// - there is a sign that the hub lost state: this connection's `authenticate` showed
///   lost state or a changed node instance, or the node rejected the job with
///   `stale_epoch` and has not been reconciled since;
/// - the node meets the job's lasting requirements, by the scheduler's own check (for a
///   node that is gone, without labels and whether it is enabled: [`sched::NodeNow`]);
/// - the attempt's lease epoch is not above this connection's reported
///   `highestLeaseEpoch`.
///
/// Otherwise a node, or an agent that reads its node's token, could take over any queued
/// job by reporting it, also one whose requirements the node does not meet. The caller
/// revokes an attempt that is not adopted.
pub(crate) fn adopt(
    core: &Core,
    tx: &Connection,
    fx: &mut Effects,
    node: &str,
    r: &RunningAttempt,
    facts: &ConnFacts,
    now: i64,
) -> Result<bool, Fail> {
    let epoch = r.lease_epoch.get();
    if epoch > store::MAX_COUNTER || epoch > facts.highest_lease_epoch {
        return Ok(false);
    }
    let Some(job) = store::job(tx, r.job.get())? else {
        return Ok(false);
    };
    let same_job = match r.job_key {
        Some(key) => job.key == Some(key),
        // A node of 1.1, or an attempt launched before its upgrade: only the number tells.
        None => store::restore_cutoff(tx)?.is_none_or(|cutoff| job.id <= cutoff),
    };
    if !same_job {
        tracing::debug!(
            node,
            job = job.id,
            epoch,
            "the attempt is of another job that had this number: not adopting"
        );
        return Ok(false);
    }
    if job.state == JobState::Finished
        || !store::live_attempts_of_job(tx, job.id)?.is_empty()
        || store::attempt(tx, job.id, r.attempt.get())?.is_some()
    {
        return Ok(false);
    }
    if !facts.lost_state_sign
        && !sched::stale_epoch_since(
            &sched::rejections(tx, job.id)?,
            node,
            facts.reconciled_at_ms,
        )
    {
        tracing::debug!(
            node,
            job = job.id,
            epoch,
            "no sign of lost state: not adopting"
        );
        return Ok(false);
    }
    if !sched::meets_lasting_requirements(core, tx, node, &job, facts.node_now)? {
        tracing::debug!(
            node,
            job = job.id,
            epoch,
            "the node does not meet the job's requirements: not adopting"
        );
        return Ok(false);
    }
    let (phase, state, accepted) = match r.phase {
        AttemptPhase::Preparing => ("assigned", JobState::Assigned, None),
        AttemptPhase::Launching => ("launching", JobState::Assigned, Some(now)),
        AttemptPhase::Stopping => ("stopping", JobState::Stopping, Some(now)),
        _ => ("running", JobState::Running, Some(now)),
    };
    tx.execute(
        "INSERT INTO attempts (job, attempt, node, lease_epoch, phase, assigned_at_ms, accepted_at_ms, stop_requested)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        params![
            i64_of(job.id),
            r.attempt.get(),
            node,
            i64_of(epoch),
            phase,
            now,
            accepted,
            i64::from(r.stop_requested)
        ],
    )?;
    for resource in &job.requires().resources {
        tx.execute(
            "INSERT OR IGNORE INTO leases (node, resource, job, attempt, lease_epoch, acquired_at_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![node, resource.as_str(), i64_of(job.id), r.attempt.get(), i64_of(epoch), now],
        )?;
    }
    tx.execute(
        "UPDATE jobs SET attempts = max(attempts, ?2) WHERE id = ?1",
        params![i64_of(job.id), r.attempt.get()],
    )?;
    store::raise_counter(tx, "lease_epoch", epoch)?;
    store::raise_counter(tx, "job", job.id)?;
    store::set_job_state(tx, fx, job.id, state, now)?;
    store::log_event(
        tx,
        "attempt",
        &format!("{}/{}", job.id, r.attempt.get()),
        "adopted",
        Some(serde_json::json!({ "node": node, "leaseEpoch": epoch })),
        now,
    )?;
    fx.nodes.insert(node.to_owned());
    Ok(true)
}
