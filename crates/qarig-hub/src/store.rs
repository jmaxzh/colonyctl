//! Rows and state transitions shared by the API, the scheduler and the node protocol.
//! Every function here runs inside a transaction and records what changed in
//! [`Effects`].

use std::collections::HashMap;

use qarig_protocol::domain::{
    AgentDefSnapshot, JobState, Outcome, Requirements, ResolvedAgentDef, RuntimeId, Verdict,
    WorkspaceSpec,
};
use qarig_protocol::ids::{AgentName, AttemptNo, InstanceId, JobId, LeaseEpoch, TaskId};
use qarig_protocol::node::blob::BlobRef;
use qarig_protocol::node::{
    Collect, CollectItem, ContinueFrom, HubFrame, JobKey, RunningAttempt, StartJob, StopJob,
    StopReason,
};
use qarig_protocol::usage::{CreditsSnapshot, RateLimitSnapshot, RateLimitStatus, TokenCounts};
use rusqlite::{Connection, OptionalExtension, params};

use crate::agents::BUNDLE_MEDIA_TYPE;
use crate::core::{Core, Effects, Fail};
use crate::sched;
use crate::util::{enum_str, i64_of, parse_enum, ts, u32_of, u64_of};

/// Attempt phases in which an attempt holds its node (`attempts.phase`).
pub(crate) const LIVE_PHASES: &str = "('assigned', 'launching', 'running', 'stopping')";

/// The parts of a job the hub's logic needs.
#[derive(Debug, Clone)]
pub(crate) struct JobCore {
    pub id: u64,
    pub task: String,
    pub agent: String,
    pub agent_def: String,
    pub inline: bool,
    pub runtime: String,
    pub prompt: String,
    pub workspace_json: String,
    pub requires_json: String,
    pub timeout_s: Option<u64>,
    pub state: JobState,
    pub attempts: u32,
    /// The only node that may run the job, if the dispatch named one.
    pub target_node: Option<String>,
    /// Which job this is, whatever its number ([`JobKey`]).
    pub key: Option<JobKey>,
    /// The attempt it goes on from.
    pub continues: Option<Continues>,
}

/// The ended attempt a job goes on from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Continues {
    pub job: u64,
    pub attempt: u32,
    /// In a new agent session, not in a copy of the attempt's.
    pub new_session: bool,
    pub git_ref: Option<String>,
}

impl JobCore {
    const COLUMNS: &'static str = "id, task, agent, agent_def, inline_definition, runtime, prompt, \
        workspace_json, requires_json, timeout_s, state, attempts, target_node, job_key, \
        continues_job, continues_attempt, continues_new_session, continues_ref";

    fn from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Self> {
        let state: String = row.get(10)?;
        Ok(Self {
            id: u64_of(row.get(0)?),
            task: row.get(1)?,
            agent: row.get(2)?,
            agent_def: row.get(3)?,
            inline: row.get::<_, i64>(4)? != 0,
            runtime: row.get(5)?,
            prompt: row.get(6)?,
            workspace_json: row.get(7)?,
            requires_json: row.get(8)?,
            timeout_s: row.get::<_, Option<i64>>(9)?.map(u64_of),
            state: parse_enum(&state).unwrap_or(JobState::Queued),
            attempts: u32_of(row.get(11)?),
            target_node: row.get(12)?,
            key: row
                .get::<_, Option<String>>(13)?
                .and_then(|key| key.parse().ok()),
            continues: match (
                row.get::<_, Option<i64>>(14)?,
                row.get::<_, Option<i64>>(15)?,
            ) {
                (Some(job), Some(attempt)) => Some(Continues {
                    job: u64_of(job),
                    attempt: u32_of(attempt),
                    new_session: row.get::<_, Option<bool>>(16)?.unwrap_or(false),
                    git_ref: row.get(17)?,
                }),
                _ => None,
            },
        })
    }

    /// The merged requirements.
    pub(crate) fn requires(&self) -> Requirements {
        serde_json::from_str(&self.requires_json).unwrap_or_default()
    }

    /// The workspace.
    pub(crate) fn workspace(&self) -> Option<WorkspaceSpec> {
        serde_json::from_str(&self.workspace_json).ok()
    }
}

/// Loads a job.
pub(crate) fn job(conn: &Connection, id: u64) -> Result<Option<JobCore>, Fail> {
    let sql = format!("SELECT {} FROM jobs WHERE id = ?1", JobCore::COLUMNS);
    Ok(conn
        .query_row(&sql, [i64_of(id)], JobCore::from_row)
        .optional()?)
}

/// Loads the queued jobs in dispatch order. (`state <> 'finished'` lets SQLite use the
/// index `jobs_unfinished`; it does not infer it from `state = 'queued'`.)
pub(crate) fn queued_jobs(conn: &Connection) -> Result<Vec<JobCore>, Fail> {
    let sql = format!(
        "SELECT {} FROM jobs WHERE state = 'queued' AND state <> 'finished' ORDER BY id",
        JobCore::COLUMNS
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map([], JobCore::from_row)?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// The parts of an attempt the hub's logic needs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AttemptCore {
    pub job: u64,
    pub attempt: u32,
    pub node: String,
    pub lease_epoch: u64,
    pub phase: String,
    pub accepted: bool,
    pub stop_requested: bool,
    pub outcome: Option<String>,
}

impl AttemptCore {
    const COLUMNS: &'static str =
        "job, attempt, node, lease_epoch, phase, accepted_at_ms, stop_requested, outcome";

    fn from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            job: u64_of(row.get(0)?),
            attempt: u32_of(row.get(1)?),
            node: row.get(2)?,
            lease_epoch: u64_of(row.get(3)?),
            phase: row.get(4)?,
            accepted: row.get::<_, Option<i64>>(5)?.is_some(),
            stop_requested: row.get::<_, i64>(6)? != 0,
            outcome: row.get(7)?,
        })
    }

    /// Whether the attempt still holds its node.
    pub(crate) fn is_live(&self) -> bool {
        matches!(
            self.phase.as_str(),
            "assigned" | "launching" | "running" | "stopping"
        )
    }
}

/// The attempt a node runs under `epoch`.
pub(crate) fn attempt_by_epoch(
    conn: &Connection,
    node: &str,
    epoch: u64,
) -> Result<Option<AttemptCore>, Fail> {
    let sql = format!(
        "SELECT {} FROM attempts WHERE node = ?1 AND lease_epoch = ?2",
        AttemptCore::COLUMNS
    );
    Ok(conn
        .query_row(&sql, params![node, i64_of(epoch)], AttemptCore::from_row)
        .optional()?)
}

/// An attempt by job and number.
pub(crate) fn attempt(
    conn: &Connection,
    job: u64,
    attempt: u32,
) -> Result<Option<AttemptCore>, Fail> {
    let sql = format!(
        "SELECT {} FROM attempts WHERE job = ?1 AND attempt = ?2",
        AttemptCore::COLUMNS
    );
    Ok(conn
        .query_row(&sql, params![i64_of(job), attempt], AttemptCore::from_row)
        .optional()?)
}

/// The live attempts on a node.
pub(crate) fn live_attempts(conn: &Connection, node: &str) -> Result<Vec<AttemptCore>, Fail> {
    let sql = format!(
        "SELECT {} FROM attempts WHERE node = ?1 AND phase IN {LIVE_PHASES} ORDER BY lease_epoch",
        AttemptCore::COLUMNS
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map([node], AttemptCore::from_row)?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// The live attempts of a job.
pub(crate) fn live_attempts_of_job(conn: &Connection, job: u64) -> Result<Vec<AttemptCore>, Fail> {
    let sql = format!(
        "SELECT {} FROM attempts WHERE job = ?1 AND phase IN {LIVE_PHASES}",
        AttemptCore::COLUMNS
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map([i64_of(job)], AttemptCore::from_row)?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// Appends to the hub's event log.
pub(crate) fn log_event(
    conn: &Connection,
    entity: &str,
    id: &str,
    kind: &str,
    data: Option<serde_json::Value>,
    now: i64,
) -> Result<(), Fail> {
    conn.execute(
        "INSERT INTO events (at_ms, entity, entity_id, kind, data_json) VALUES (?1, ?2, ?3, ?4, ?5)",
        params![now, entity, id, kind, data.map(|d| d.to_string())],
    )?;
    Ok(())
}

/// Records activity on a task (board ordering).
pub(crate) fn touch_task(conn: &Connection, task: &str, now: i64) -> Result<(), Fail> {
    conn.execute(
        "UPDATE tasks SET last_activity_at_ms = ?2 WHERE id = ?1",
        params![task, now],
    )?;
    Ok(())
}

/// Sets a job's state (not `finished`; see [`finish_job`]).
pub(crate) fn set_job_state(
    conn: &Connection,
    fx: &mut Effects,
    job: u64,
    state: JobState,
    now: i64,
) -> Result<(), Fail> {
    let changed = conn.execute(
        "UPDATE jobs SET state = ?2, quiet_since_ms = CASE WHEN ?2 = 'running' THEN quiet_since_ms ELSE NULL END
         WHERE id = ?1 AND state <> 'finished' AND state <> ?2",
        params![i64_of(job), enum_str(&state)],
    )?;
    if changed > 0 {
        log_event(conn, "job", &job.to_string(), &enum_str(&state), None, now)?;
        if let Some(task) = task_of(conn, job)? {
            touch_task(conn, &task, now)?;
        }
        fx.job(job);
    }
    Ok(())
}

fn task_of(conn: &Connection, job: u64) -> Result<Option<String>, Fail> {
    Ok(conn
        .query_row("SELECT task FROM jobs WHERE id = ?1", [i64_of(job)], |r| {
            r.get(0)
        })
        .optional()?)
}

/// How a job ended.
#[derive(Debug, Clone, Default)]
pub(crate) struct Ending {
    pub verdict: Option<Verdict>,
    pub verdict_summary: Option<String>,
    pub error: Option<String>,
}

/// Finishes a job with the hub's decided outcome, resolves its open stop requests and
/// wakes waiters. Does nothing if the job already finished.
pub(crate) fn finish_job(
    conn: &Connection,
    fx: &mut Effects,
    job: u64,
    outcome: Outcome,
    ending: &Ending,
    now: i64,
) -> Result<bool, Fail> {
    let changed = conn.execute(
        "UPDATE jobs SET state = 'finished', outcome = ?2, verdict = ?3, verdict_summary = ?4, error = ?5,
                finished_at_ms = ?6, quiet_since_ms = NULL
         WHERE id = ?1 AND state <> 'finished'",
        params![
            i64_of(job),
            enum_str(&outcome),
            ending.verdict.as_ref().map(enum_str),
            ending.verdict_summary,
            ending.error,
            now
        ],
    )?;
    if changed == 0 {
        return Ok(false);
    }
    let effect = if outcome == Outcome::Stopped {
        "stopped"
    } else {
        "no_change"
    };
    conn.execute(
        "UPDATE stop_requests SET resolved_at_ms = ?2, effect = ?3 WHERE job = ?1 AND resolved_at_ms IS NULL",
        params![i64_of(job), now, effect],
    )?;
    crate::messages::job_ended(conn, job, now)?;
    log_event(
        conn,
        "job",
        &job.to_string(),
        "finished",
        Some(serde_json::json!({ "outcome": outcome })),
        now,
    )?;
    if let Some(task) = task_of(conn, job)? {
        touch_task(conn, &task, now)?;
    }
    fx.job(job);
    fx.wake = true;
    fx.kick = true;
    Ok(true)
}

/// Releases the unreleased leases of an attempt.
pub(crate) fn release_leases(
    conn: &Connection,
    job: u64,
    attempt: u32,
    reason: &str,
    now: i64,
) -> Result<(), Fail> {
    conn.execute(
        "UPDATE leases SET released_at_ms = ?3, release_reason = ?4
         WHERE job = ?1 AND attempt = ?2 AND released_at_ms IS NULL",
        params![i64_of(job), attempt, now, reason],
    )?;
    Ok(())
}

/// Why the hub ends an attempt without a report from its node.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Unreported {
    /// The node is connected, its backlog is in, and it does not report the attempt.
    NodeReportedNothing,
    /// The node stayed offline beyond `lost_after_s`: whether it accepted the attempt
    /// meanwhile is unknown.
    NodeUnreachable,
    /// The hub was restored from a backup and the node, connected with its backlog in, does
    /// not report the attempt: it may have run it, or rejected it, since the backup.
    HubRestored,
    /// The node was forgotten: its token no longer works, so it can report nothing more.
    NodeForgotten,
}

/// The error of a job that ended as `lost` because the hub was restored from a backup.
const RESTORED_ERROR: &str = "the hub was restored from a backup, and whether this job ran \
     since the backup is not known; dispatch it again if it should run";

/// Ends an attempt the hub gave up on: `lost`, or `stopped` when a stop was requested
/// before the node accepted it and the node, connected with its backlog in, reports
/// nothing of it (protocol §7.2). A node that stays offline may have accepted and run
/// the attempt meanwhile, so its attempts always end `lost`. Finishes the job if this
/// was its current attempt.
pub(crate) fn end_attempt_unreported(
    conn: &Connection,
    fx: &mut Effects,
    attempt: &AttemptCore,
    why: Unreported,
    now: i64,
) -> Result<(), Fail> {
    let job = self::job(conn, attempt.job)?;
    let stop_before_accept = why == Unreported::NodeReportedNothing
        && !attempt.accepted
        && (attempt.phase == "stopping"
            || job.as_ref().is_some_and(|j| j.state == JobState::Stopping));
    let (phase, outcome) = if stop_before_accept {
        ("ended", Outcome::Stopped)
    } else {
        ("lost", Outcome::Lost)
    };
    conn.execute(
        "UPDATE attempts SET phase = ?3, outcome = ?4, ended_at_ms = ?5
         WHERE job = ?1 AND attempt = ?2",
        params![
            i64_of(attempt.job),
            attempt.attempt,
            phase,
            enum_str(&outcome),
            now
        ],
    )?;
    release_leases(
        conn,
        attempt.job,
        attempt.attempt,
        if stop_before_accept {
            "stopped"
        } else {
            "lost"
        },
        now,
    )?;
    record_concurrent_jobs(conn, attempt.job, attempt.attempt)?;
    if let Some(job) = job
        && job.attempts == attempt.attempt
        && job.state != JobState::Finished
    {
        let ending = Ending {
            error: match why {
                Unreported::HubRestored => Some(RESTORED_ERROR.to_owned()),
                Unreported::NodeForgotten => Some(format!(
                    "node `{}` was forgotten before it reported how the job ended",
                    attempt.node
                )),
                Unreported::NodeReportedNothing | Unreported::NodeUnreachable => None,
            },
            ..Ending::default()
        };
        finish_job(conn, fx, job.id, outcome, &ending, now)?;
    }
    fx.job(attempt.job);
    fx.nodes.insert(attempt.node.clone());
    fx.kick = true;
    Ok(())
}

/// The account HMAC of an attempt's session, if known.
fn account_of(conn: &Connection, job: u64, attempt: u32) -> Result<Option<String>, Fail> {
    Ok(conn
        .query_row(
            "SELECT account_hmac FROM sessions
              WHERE job = ?1 AND attempt = ?2 AND account_hmac IS NOT NULL ORDER BY id LIMIT 1",
            params![i64_of(job), attempt],
            |r| r.get(0),
        )
        .optional()?)
}

/// An attempt's time span on the hub's clock: from when the hub applied its
/// `job_accepted` (when it was assigned, if never accepted) to when the hub decided its
/// end (`i64::MAX` while it runs), and whether it ended.
fn attempt_span(
    conn: &Connection,
    job: u64,
    attempt: u32,
) -> Result<Option<(i64, i64, bool)>, Fail> {
    Ok(conn
        .query_row(
            "SELECT coalesce(accepted_at_ms, assigned_at_ms), ended_at_ms, phase IN ('ended', 'lost')
               FROM attempts WHERE job = ?1 AND attempt = ?2",
            params![i64_of(job), attempt],
            |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, Option<i64>>(1)?.unwrap_or(i64::MAX),
                    r.get::<_, bool>(2)?,
                ))
            },
        )
        .optional()?)
}

/// The other attempts, on any node, whose session used `account` and whose span
/// overlaps `start..=end` (rejected attempts never ran).
fn overlapping_attempts(
    conn: &Connection,
    job: u64,
    attempt: u32,
    account: &str,
    (start, end): (i64, i64),
) -> Result<Vec<(u64, u32, bool)>, Fail> {
    let mut select = conn.prepare(
        "SELECT o.job, o.attempt, o.phase IN ('ended', 'lost') FROM attempts o
          WHERE NOT (o.job = ?1 AND o.attempt = ?2) AND o.phase <> 'rejected'
            AND coalesce(o.accepted_at_ms, o.assigned_at_ms) <= ?4
            AND (o.ended_at_ms IS NULL OR o.ended_at_ms >= ?3)
            AND EXISTS (SELECT 1 FROM sessions s
                         WHERE s.job = o.job AND s.attempt = o.attempt AND s.account_hmac = ?5)",
    )?;
    let rows = select
        .query_map(params![i64_of(job), attempt, start, end, account], |r| {
            Ok((u64_of(r.get(0)?), u32_of(r.get(1)?), r.get::<_, bool>(2)?))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}

/// Sets `attempts.concurrent_jobs` of an ended attempt: how many other attempts, on any
/// node, used the same agent account (`sessions.account_hmac`) while it ran, by the
/// hub's clock ([`attempt_span`]). Left `NULL` while the attempt's account is unknown or
/// it has not ended.
pub(crate) fn record_concurrent_jobs(
    conn: &Connection,
    job: u64,
    attempt: u32,
) -> Result<(), Fail> {
    let Some(account) = account_of(conn, job, attempt)? else {
        return Ok(());
    };
    let Some((start, end, ended)) = attempt_span(conn, job, attempt)? else {
        return Ok(());
    };
    if !ended {
        return Ok(());
    }
    let others = overlapping_attempts(conn, job, attempt, &account, (start, end))?;
    conn.execute(
        "UPDATE attempts SET concurrent_jobs = ?3 WHERE job = ?1 AND attempt = ?2",
        params![i64_of(job), attempt, i64_of(others.len() as u64)],
    )?;
    Ok(())
}

/// An attempt's account became known (`session_info.accountHmac`): counts it, if it
/// ended, and counts again the ended attempts of the same account that overlapped it,
/// which could not see it when they ended.
pub(crate) fn account_known(conn: &Connection, job: u64, attempt: u32) -> Result<(), Fail> {
    record_concurrent_jobs(conn, job, attempt)?;
    let (Some(account), Some((start, end, _))) = (
        account_of(conn, job, attempt)?,
        attempt_span(conn, job, attempt)?,
    ) else {
        return Ok(());
    };
    for (other_job, other_attempt, ended) in
        overlapping_attempts(conn, job, attempt, &account, (start, end))?
    {
        if ended {
            record_concurrent_jobs(conn, other_job, other_attempt)?;
        }
    }
    Ok(())
}

/// The definition a job was dispatched with, and the bundles of its skills.
pub(crate) fn snapshot(
    conn: &Connection,
    job: &JobCore,
) -> Result<(AgentDefSnapshot, Vec<BlobRef>), Fail> {
    let definition_json: String = conn.query_row(
        "SELECT definition_json FROM agent_defs WHERE hash = ?1",
        [&job.agent_def],
        |r| r.get(0),
    )?;
    let definition: ResolvedAgentDef = serde_json::from_str(&definition_json)?;
    let hash = job
        .agent_def
        .parse()
        .map_err(|_| Fail::Other("stored definition hash is malformed".to_owned()))?;
    let bundles = definition
        .skills
        .iter()
        .map(|s| BlobRef {
            sha256: s.sha256,
            size: s.size,
            media_type: Some(BUNDLE_MEDIA_TYPE.to_owned()),
        })
        .collect();
    let snapshot = AgentDefSnapshot {
        name: AgentName::new(job.agent.clone()),
        inline: job.inline,
        hash,
        definition,
    };
    Ok((snapshot, bundles))
}

/// Builds the `start_job` frame of an attempt from the stored job and snapshot.
pub(crate) fn start_job_frame(
    conn: &Connection,
    job: &JobCore,
    attempt: u32,
    lease_epoch: u64,
    question_wait_s: u32,
) -> Result<HubFrame, Fail> {
    let (agent, bundles) = snapshot(conn, job)?;
    let workspace = job
        .workspace()
        .ok_or_else(|| Fail::Other(format!("job {} has a malformed workspace", job.id)))?;
    Ok(HubFrame::StartJob(StartJob {
        job: JobId::new(job.id),
        task: TaskId::new(job.task.clone()),
        attempt: AttemptNo::new(attempt),
        lease_epoch: LeaseEpoch::new(lease_epoch),
        job_key: job.key,
        agent,
        workspace,
        prompt: job.prompt.clone(),
        checks: crate::reports::specs(conn, job.id)?,
        bundles,
        resources: job.requires().resources,
        timeout_s: job.timeout_s,
        question_wait_s: (question_wait_s > 0).then_some(question_wait_s),
        continues: job
            .continues
            .as_ref()
            .map(|from| continue_from(conn, from))
            .transpose()?,
        code: crate::files::code(conn, job.id)?,
        files: crate::files::of_job(conn, job.id)?,
    }))
}

/// What the node needs to know of the attempt a job goes on from.
fn continue_from(conn: &Connection, from: &Continues) -> Result<ContinueFrom, Fail> {
    let gone = || Fail::Other(format!("job {} is not recorded any more", from.job));
    let earlier = attempt(conn, from.job, from.attempt)?.ok_or_else(gone)?;
    let key = job(conn, from.job)?.ok_or_else(gone)?.key;
    Ok(ContinueFrom {
        job: JobId::new(from.job),
        attempt: AttemptNo::new(from.attempt),
        lease_epoch: LeaseEpoch::new(earlier.lease_epoch),
        job_key: key,
        new_session: from.new_session,
        git_ref: from.git_ref.clone(),
        usage: if from.new_session {
            None
        } else {
            session_usage(conn, from)?
        },
    })
}

/// The tokens a session has used up to the end of an attempt, with those of the attempts it was
/// copied from.
fn session_usage(conn: &Connection, last: &Continues) -> Result<Option<TokenCounts>, Fail> {
    let mut total: Option<TokenCounts> = None;
    let mut at = Some((last.job, last.attempt));
    while let Some((id, number)) = at {
        if let Some(used) = crate::usage::totals(conn, id, number)? {
            total = Some(total.map_or(used, |t| t + used));
        }
        // A job only goes on from one with a smaller number, so this ends.
        at = job(conn, id)?
            .and_then(|j| j.continues)
            .filter(|c| !c.new_session && c.job < id)
            .map(|c| (c.job, c.attempt));
    }
    Ok(total)
}

/// A `stop_job` frame.
pub(crate) fn stop_job_frame(
    job: u64,
    attempt: u32,
    lease_epoch: u64,
    reason: StopReason,
    grace_s: u32,
) -> HubFrame {
    HubFrame::StopJob(StopJob {
        job: JobId::new(job),
        attempt: AttemptNo::new(attempt),
        lease_epoch: LeaseEpoch::new(lease_epoch),
        reason,
        grace_s,
    })
}

/// `collect` of an attempt's files (protocol §8.2): the raw output archive, the agent's
/// transcript and the archived telemetry. The hub asks for every item when it applies
/// the `job_finished` of an attempt whose process started, and again on every new
/// connection of the node and every hour for the items that have not arrived
/// ([`uncollected_attempts`]), while it has room for them.
/// [`crate::core::Core::send_frame`] leaves out items the node's protocol version does not
/// define.
pub(crate) fn collect_frame(
    job: u64,
    attempt: u32,
    lease_epoch: u64,
    items: Vec<CollectItem>,
) -> HubFrame {
    HubFrame::Collect(Collect {
        job: JobId::new(job),
        attempt: AttemptNo::new(attempt),
        lease_epoch: LeaseEpoch::new(lease_epoch),
        items,
    })
}

/// How long after its end the hub keeps asking a node for an attempt's files.
/// Nodes keep them as long (`[node] keep_job_dirs_days`, at least 14 days without the hub).
pub(crate) const COLLECT_WINDOW_MS: i64 = 14 * 24 * 60 * 60 * 1000;

/// The most attempts [`uncollected_attempts`] returns per item.
const UNCOLLECTED_PER_ITEM: i64 = 100;

/// An attempt with the `collect` items whose artifact has not arrived.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Uncollected {
    pub job: u64,
    pub attempt: u32,
    pub lease_epoch: u64,
    pub items: Vec<CollectItem>,
}

/// The attempts of `node` that the node reported ended after their process started,
/// within [`COLLECT_WINDOW_MS`] before `now`, with those of `items` whose artifact has not
/// arrived, oldest first. A transcript is asked for only when the attempt has a session.
/// Each item is looked up on its own, for at most the [`UNCOLLECTED_PER_ITEM`] newest
/// attempts: attempts that never get an item (telemetry off, a transcript the runtime
/// cannot collect) then never keep a recent attempt, whose `collect` was missed, from
/// being asked again.
pub(crate) fn uncollected_attempts(
    conn: &Connection,
    node: &str,
    now: i64,
    items: &[CollectItem],
) -> Result<Vec<Uncollected>, Fail> {
    let mut stmt = conn.prepare(
        "SELECT a.job, a.attempt, a.lease_epoch FROM attempts a
          WHERE a.node = ?1 AND a.node_outcome IS NOT NULL
            AND coalesce(a.process_end, 'unknown') <> 'not_started'
            AND coalesce(a.ended_at_ms, a.assigned_at_ms) >= ?2
            AND (?3 <> 'transcript' OR a.session_id IS NOT NULL)
            AND NOT EXISTS (SELECT 1 FROM artifacts f
                             WHERE f.job = a.job AND f.attempt = a.attempt AND f.kind = ?3)
          ORDER BY a.lease_epoch DESC LIMIT ?4",
    )?;
    let mut missing: std::collections::BTreeMap<u64, (u64, u32, Vec<CollectItem>)> =
        std::collections::BTreeMap::new();
    for item in items {
        // Evidence is named by the results; what of it has not arrived is missing.
        if *item == CollectItem::Files {
            for (job, attempt, epoch) in attempts_without_evidence(conn, node, now)? {
                missing
                    .entry(epoch)
                    .or_insert_with(|| (job, attempt, Vec::new()))
                    .2
                    .push(*item);
            }
            continue;
        }
        let kind = enum_str(&item.artifact_kind());
        let rows = stmt
            .query_map(
                params![node, now - COLLECT_WINDOW_MS, kind, UNCOLLECTED_PER_ITEM],
                |r| {
                    Ok((
                        u64_of(r.get::<_, i64>(0)?),
                        u32_of(r.get::<_, i64>(1)?),
                        u64_of(r.get::<_, i64>(2)?),
                    ))
                },
            )?
            .collect::<Result<Vec<_>, _>>()?;
        for (job, attempt, epoch) in rows {
            missing
                .entry(epoch)
                .or_insert_with(|| (job, attempt, Vec::new()))
                .2
                .push(*item);
        }
    }
    Ok(missing
        .into_iter()
        .map(|(lease_epoch, (job, attempt, items))| Uncollected {
            job,
            attempt,
            lease_epoch,
            items,
        })
        .collect())
}

/// The ended attempts of `node` with evidence that has not arrived: job, attempt and lease
/// epoch.
fn attempts_without_evidence(
    conn: &Connection,
    node: &str,
    now: i64,
) -> Result<Vec<(u64, u32, u64)>, Fail> {
    let mut stmt = conn.prepare(
        "SELECT a.job, a.attempt, a.lease_epoch FROM attempts a
          WHERE a.node = ?1 AND a.node_outcome IS NOT NULL
            AND coalesce(a.ended_at_ms, a.assigned_at_ms) >= ?2
            AND EXISTS (SELECT 1 FROM check_evidence e
                         WHERE e.job = a.job AND e.attempt = a.attempt
                           AND NOT EXISTS (SELECT 1 FROM artifacts f
                                            WHERE f.job = a.job AND f.attempt = a.attempt AND f.kind = 'file'
                                              AND f.sha256 = e.sha256))
          ORDER BY a.lease_epoch DESC LIMIT ?3",
    )?;
    let rows = stmt
        .query_map(
            params![node, now - COLLECT_WINDOW_MS, UNCOLLECTED_PER_ITEM],
            |r| {
                Ok((
                    u64_of(r.get::<_, i64>(0)?),
                    u32_of(r.get::<_, i64>(1)?),
                    u64_of(r.get::<_, i64>(2)?),
                ))
            },
        )?
        .collect::<Result<_, _>>()?;
    Ok(rows)
}

/// Whether `text` is a full git object id (SHA-1 or SHA-256): the board shows it and people
/// paste it into commands.
pub(crate) fn is_object_id(text: &str) -> bool {
    matches!(text.len(), 40 | 64) && text.bytes().all(|b| b.is_ascii_hexdigit())
}

/// The latest stored snapshot of every quota window that has not reset at `now`, by node:
/// what the hub knows of the nodes' quotas after it started, until their first heartbeat. A
/// node whose account is used up would otherwise get a job the moment it connects.
pub(crate) fn latest_rate_limits(
    conn: &Connection,
    now: i64,
) -> Result<HashMap<String, Vec<RateLimitSnapshot>>, Fail> {
    // With one `max()`, SQLite takes the other columns from the row that has it.
    let mut stmt = conn.prepare(
        "SELECT node, runtime, limit_id, max(node_observed_at_ms), plan, window_minutes, used, limit_units,
                used_percent, resets_at_ms, status, has_credits, unlimited_credits, spend_limit_reached, main_limit
           FROM rate_limits
          WHERE resets_at_ms > ?1 AND node IN (SELECT name FROM nodes WHERE forgotten_at_ms IS NULL)
          GROUP BY node, runtime, limit_id",
    )?;
    let rows = stmt.query_map([now], |r| {
        let credits: (Option<bool>, Option<bool>) = (r.get(11)?, r.get(12)?);
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            RateLimitSnapshot {
                runtime: RuntimeId::Codex,
                limit_id: r.get(2)?,
                observed_at: ts(r.get(3)?),
                plan: r.get(4)?,
                window_minutes: r.get(5)?,
                used: r.get::<_, Option<i64>>(6)?.map(u64_of),
                limit: r.get::<_, Option<i64>>(7)?.map(u64_of),
                used_percent: r.get(8)?,
                resets_at: r.get::<_, Option<i64>>(9)?.map(ts),
                status: r
                    .get::<_, Option<String>>(10)?
                    .and_then(|s| parse_enum::<RateLimitStatus>(&s)),
                credits: credits.0.map(|has_credits| CreditsSnapshot {
                    has_credits,
                    unlimited: credits.1.unwrap_or(false),
                }),
                spend_limit_reached: r.get(13)?,
                main: r.get(14)?,
            },
        ))
    })?;
    let mut latest: HashMap<String, Vec<RateLimitSnapshot>> = HashMap::new();
    for row in rows {
        let (node, runtime, snapshot) = row?;
        let Ok(runtime) = runtime.parse() else {
            continue;
        };
        latest.entry(node).or_default().push(RateLimitSnapshot {
            runtime,
            ..snapshot
        });
    }
    Ok(latest)
}

/// Takes the next value of a hub counter (`job` or `lease_epoch`).
pub(crate) fn next_counter(conn: &Connection, name: &str) -> Result<u64, Fail> {
    let next: Option<i64> = conn
        .query_row(
            "UPDATE hub_counters SET next = next + 1 WHERE name = ?1 AND next <= ?2
             RETURNING next - 1",
            params![name, i64_of(MAX_COUNTER)],
            |r| r.get(0),
        )
        .optional()?;
    next.map(u64_of)
        .ok_or_else(|| Fail::Other(format!("the hub's `{name}` counter is exhausted")))
}

/// The highest value a hub counter (job ids, lease epochs) may take: the largest integer
/// JSON numbers carry exactly. Nodes report values above it as a protocol error.
pub(crate) const MAX_COUNTER: u64 = (1 << 53) - 1;

/// Raises a hub counter so that its next value is above `seen`. Refuses values above
/// [`MAX_COUNTER`] (they would make the counter overflow).
pub(crate) fn raise_counter(conn: &Connection, name: &str, seen: u64) -> Result<(), Fail> {
    if seen > MAX_COUNTER {
        return Err(Fail::Other(format!(
            "`{name}` {seen} is above the hub's limit {MAX_COUNTER}"
        )));
    }
    conn.execute(
        "UPDATE hub_counters SET next = max(next, ?2 + 1) WHERE name = ?1",
        params![name, i64_of(seen)],
    )?;
    Ok(())
}

/// The highest value a hub counter has given out (0 if none).
pub(crate) fn counter_highest(conn: &Connection, name: &str) -> Result<u64, Fail> {
    let next: i64 = conn.query_row(
        "SELECT next FROM hub_counters WHERE name = ?1",
        [name],
        |r| r.get(0),
    )?;
    Ok(u64_of(next - 1))
}

/// The `hub_meta` key of the nodes the hub waits to reconcile with after they showed that
/// it lost state (data model §3.5): a JSON array of [`PendingNode`]. Absent means none.
pub(crate) const RECONCILE_PENDING_KEY: &str = "reconcile_pending";

/// A node the hub has not reconciled with since it found that it lost state: one whose
/// `authenticate` showed the loss, or one that may have run jobs the hub does not know of
/// ([`record_lost_state`]). While any is pending the scheduler assigns no new work to any
/// node (protocol §7.1).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PendingNode {
    /// The node.
    pub node: String,
    /// Since when the hub waits for it (hub clock).
    pub since_ms: i64,
    /// The attempts it reported in the `authenticate` that showed the loss (`running`);
    /// empty for a node that showed none. Should it stay offline
    /// beyond `lost_after_s` before the hub reconciled with it, they are recorded and end
    /// as `lost` with its other attempts, so that their jobs, still queued in the hub's
    /// records, do not go to another node while it may still run them.
    #[serde(default)]
    pub running: Vec<RunningAttempt>,
    /// The `highestLeaseEpoch` of that `authenticate`.
    #[serde(default)]
    pub highest_lease_epoch: u64,
}

/// The value of a fact about this installation (`hub_meta`), if it is recorded.
pub(crate) fn meta(conn: &Connection, key: &str) -> Result<Option<String>, Fail> {
    Ok(conn
        .query_row("SELECT value FROM hub_meta WHERE key = ?1", [key], |r| {
            r.get(0)
        })
        .optional()?)
}

/// Records a fact about this installation, replacing an earlier value.
fn set_meta(conn: &Connection, key: &str, value: &str) -> Result<(), Fail> {
    conn.execute(
        "INSERT INTO hub_meta (key, value) VALUES (?1, ?2)
         ON CONFLICT (key) DO UPDATE SET value = excluded.value",
        [key, value],
    )?;
    Ok(())
}

/// The nodes the hub waits to reconcile with, in the order they showed the loss. A value
/// the hub cannot read is an error: treating it as empty would assign work during a
/// reconciliation.
pub(crate) fn reconcile_pending(conn: &Connection) -> Result<Vec<PendingNode>, Fail> {
    let text = meta(conn, RECONCILE_PENDING_KEY)?;
    match text {
        None => Ok(Vec::new()),
        Some(text) => serde_json::from_str(&text).map_err(|e| {
            Fail::Other(format!(
                "hub_meta.{RECONCILE_PENDING_KEY} is not a list of pending nodes: {e}"
            ))
        }),
    }
}

fn store_reconcile_pending(conn: &Connection, pending: &[PendingNode]) -> Result<(), Fail> {
    if pending.is_empty() {
        conn.execute(
            "DELETE FROM hub_meta WHERE key = ?1",
            [RECONCILE_PENDING_KEY],
        )?;
    } else {
        set_meta(
            conn,
            RECONCILE_PENDING_KEY,
            &serde_json::to_string(pending)?,
        )?;
    }
    Ok(())
}

/// Adds `node` to the nodes the hub waits to reconcile with, with the attempts and the
/// highest lease epoch its `authenticate` reported; a node already there keeps its time
/// and takes the latest report. Returns whether it was added.
pub(crate) fn add_reconcile_pending(
    conn: &Connection,
    node: &str,
    now: i64,
    running: &[RunningAttempt],
    highest_lease_epoch: u64,
) -> Result<bool, Fail> {
    let mut pending = reconcile_pending(conn)?;
    let added = match pending.iter_mut().find(|p| p.node == node) {
        Some(known) => {
            known.running = running.to_vec();
            known.highest_lease_epoch = known.highest_lease_epoch.max(highest_lease_epoch);
            false
        }
        None => {
            pending.push(PendingNode {
                node: node.to_owned(),
                since_ms: now,
                running: running.to_vec(),
                highest_lease_epoch,
            });
            true
        }
    };
    store_reconcile_pending(conn, &pending)?;
    Ok(added)
}

/// The `hub_meta` key of the restore cutoff (data model §3.5): the highest job id in use
/// when the hub started with a database restored from a backup. Jobs up to it may have run
/// without this database knowing. Absent when the database was never restored.
pub(crate) const RESTORE_CUTOFF_KEY: &str = "restore_cutoff_job";

/// How far `up --after-restore` skips ahead with job ids and lease epochs, so that new ones
/// never meet those given out between the backup and the restore.
pub(crate) const RESTORE_SKIP: u64 = 100_000;

/// The restore cutoff, if the database was ever restored.
pub(crate) fn restore_cutoff(conn: &Connection) -> Result<Option<u64>, Fail> {
    let text = meta(conn, RESTORE_CUTOFF_KEY)?;
    text.map(|text| {
        text.parse()
            .map_err(|_| Fail::Other(format!("hub_meta.{RESTORE_CUTOFF_KEY} is not a job id")))
    })
    .transpose()
}

/// Records that the hub lost state: a new instance id, the time, and `cutoff`, the highest
/// job id in use when it started with the restored database (a later restore only raises the
/// recorded one). Then the hub waits to reconcile with every enabled node it has not
/// reconciled with since it started (`reconciled`): what such a node ran since the backup is
/// not known yet, and one that shows no loss itself may be about to get a job that another
/// one ran (ADR 0025).
pub(crate) fn record_lost_state(
    conn: &Connection,
    cutoff: u64,
    reconciled: impl Fn(&str) -> bool,
    now: i64,
) -> Result<(), Fail> {
    let cutoff = restore_cutoff(conn)?.map_or(cutoff, |known| known.max(cutoff));
    for (key, value) in [
        ("instance_id", InstanceId::new_random().to_string()),
        ("state_lost_at_ms", now.to_string()),
        (RESTORE_CUTOFF_KEY, cutoff.to_string()),
    ] {
        set_meta(conn, key, &value)?;
    }
    let mut stmt = conn.prepare("SELECT name FROM nodes WHERE enabled = 1 ORDER BY name")?;
    let nodes: Vec<String> = stmt
        .query_map([], |r| r.get(0))?
        .collect::<Result<_, _>>()?;
    let mut pending = reconcile_pending(conn)?;
    for node in nodes {
        if !reconciled(&node) && !pending.iter().any(|p| p.node == node) {
            pending.push(PendingNode {
                node,
                since_ms: now,
                running: Vec::new(),
                highest_lease_epoch: 0,
            });
        }
    }
    store_reconcile_pending(conn, &pending)
}

/// `up --after-restore`: records the restore before any node can connect, waits for every
/// enabled node, and skips [`RESTORE_SKIP`] job ids and lease epochs.
pub(crate) fn after_restore(conn: &Connection, fx: &mut Effects, now: i64) -> Result<(), Fail> {
    record_lost_state(conn, counter_highest(conn, "job")?, |_| false, now)?;
    for counter in ["job", "lease_epoch"] {
        raise_counter(
            conn,
            counter,
            counter_highest(conn, counter)?.saturating_add(RESTORE_SKIP),
        )?;
    }
    store_may_have_run(
        conn,
        &MayHaveRun {
            all: true,
            nodes: Vec::new(),
        },
    )?;
    if reconcile_pending(conn)?.is_empty() {
        end_restore(conn, fx, now, |_| Ok(true))?;
    }
    Ok(())
}

/// The `hub_meta` key of [`MayHaveRun`] (data model §3.5), while the hub waits.
const MAY_HAVE_RUN_KEY: &str = "restore_may_have_run";

/// Which nodes may have run jobs since the backup. A job that ran since ran on a node that
/// shows the loss itself, since the hub acknowledged what the node reported about it, or on
/// one that is not there to show it. Only the jobs these nodes could run are uncertain:
/// ending every queued job would let one node, or whoever has its token, end all others'.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct MayHaveRun {
    /// Any node: the hub was started with `--after-restore`, so the loss is certain.
    #[serde(default)]
    all: bool,
    /// The nodes that showed the loss, came back with a new data directory, or were given up
    /// while the hub waited for them.
    #[serde(default)]
    nodes: Vec<String>,
}

impl MayHaveRun {
    /// Whether `node` is one of them.
    pub(crate) fn includes(&self, node: &str) -> bool {
        self.all || self.nodes.iter().any(|n| n == node)
    }
}

/// The nodes that may have run jobs since the backup.
pub(crate) fn may_have_run(conn: &Connection) -> Result<MayHaveRun, Fail> {
    let text = meta(conn, MAY_HAVE_RUN_KEY)?;
    match text {
        None => Ok(MayHaveRun::default()),
        Some(text) => serde_json::from_str(&text)
            .map_err(|e| Fail::Other(format!("hub_meta.{MAY_HAVE_RUN_KEY} is malformed: {e}"))),
    }
}

fn store_may_have_run(conn: &Connection, ran: &MayHaveRun) -> Result<(), Fail> {
    set_meta(conn, MAY_HAVE_RUN_KEY, &serde_json::to_string(ran)?)?;
    Ok(())
}

/// Adds `node` to the nodes that may have run jobs since the backup.
pub(crate) fn note_may_have_run(conn: &Connection, node: &str) -> Result<(), Fail> {
    let mut ran = may_have_run(conn)?;
    if !ran.includes(node) {
        ran.nodes.push(node.to_owned());
        store_may_have_run(conn, &ran)?;
    }
    Ok(())
}

/// The last node the hub waited for after a restore is reconciled or given up: every job up
/// to the cutoff that is still queued and that `may_have_run` ends as `lost`. No node
/// reported it, which nodes also do not do for a job they ran and reported before the
/// restore.
fn end_restore(
    conn: &Connection,
    fx: &mut Effects,
    now: i64,
    may_have_run: impl Fn(&JobCore) -> Result<bool, Fail>,
) -> Result<(), Fail> {
    conn.execute("DELETE FROM hub_meta WHERE key = ?1", [MAY_HAVE_RUN_KEY])?;
    let Some(cutoff) = restore_cutoff(conn)? else {
        return Ok(());
    };
    let ending = Ending {
        error: Some(RESTORED_ERROR.to_owned()),
        ..Ending::default()
    };
    for job in queued_jobs(conn)? {
        if job.id <= cutoff && may_have_run(&job)? {
            finish_job(conn, fx, job.id, Outcome::Lost, &ending, now)?;
        }
    }
    Ok(())
}

/// Removes `node` from the nodes the hub waits to reconcile with. Returns whether it was
/// there. With the last one, the jobs of before the restore that are still queued end in the
/// same transaction ([`end_restore`]): a hub that dies in between would run them.
pub(crate) fn remove_reconcile_pending(
    core: &Core,
    conn: &Connection,
    fx: &mut Effects,
    node: &str,
    now: i64,
) -> Result<bool, Fail> {
    let mut pending = reconcile_pending(conn)?;
    let before = pending.len();
    pending.retain(|p| p.node != node);
    if pending.len() == before {
        return Ok(false);
    }
    store_reconcile_pending(conn, &pending)?;
    if pending.is_empty() {
        let ran = may_have_run(conn)?;
        end_restore(conn, fx, now, |job| {
            for node in &ran.nodes {
                if sched::may_have_run(core, conn, node, job)? {
                    return Ok(true);
                }
            }
            Ok(ran.all)
        })?;
    }
    fx.hub_paused = true;
    fx.kick = true;
    Ok(true)
}

/// Like [`remove_reconcile_pending`], for a node the hub no longer waits for although it did
/// not come back: it may have run jobs since the backup.
pub(crate) fn give_up_reconcile_pending(
    core: &Core,
    conn: &Connection,
    fx: &mut Effects,
    node: &str,
    now: i64,
) -> Result<bool, Fail> {
    if !reconcile_pending(conn)?.iter().any(|p| p.node == node) {
        return Ok(false);
    }
    note_may_have_run(conn, node)?;
    remove_reconcile_pending(core, conn, fx, node, now)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn db() -> Connection {
        crate::db::open_in_memory().unwrap_or_else(|e| panic!("{e}"))
    }

    fn exec(conn: &Connection, sql: &str) {
        conn.execute_batch(sql)
            .unwrap_or_else(|e| panic!("{e}: {sql}"));
    }

    /// `count` ended attempts of node `n`, one per job, with lease epochs `first..`, and
    /// with a session when `session` is set.
    fn ended_attempts(conn: &Connection, first: u64, count: u64, session: bool) {
        let session = if session { "'thr-' || e" } else { "NULL" };
        exec(
            conn,
            &format!(
                "WITH RECURSIVE e(e) AS (SELECT {first} UNION ALL SELECT e + 1 FROM e
                                          WHERE e < {first} + {count} - 1)
                 INSERT INTO jobs (id, task, title, agent, agent_def, runtime, prompt,
                                   workspace_json, requires_json, state, outcome, attempts,
                                   queued_at_ms, finished_at_ms)
                 SELECT e, 't', 'x', 'tester', '{def}', 'codex', 'x', '{{}}', '{{}}',
                        'finished', 'completed', 1, 1000, 2000 FROM e;
                 WITH RECURSIVE e(e) AS (SELECT {first} UNION ALL SELECT e + 1 FROM e
                                          WHERE e < {first} + {count} - 1)
                 INSERT INTO attempts (job, attempt, node, lease_epoch, phase, assigned_at_ms,
                                       ended_at_ms, outcome, node_outcome, process_end,
                                       session_id)
                 SELECT e, 1, 'n', e, 'ended', 1000, 2000, 'completed', 'completed', 'exited',
                        {session} FROM e;",
                def = "0".repeat(64)
            ),
        );
    }

    /// Attempts that never get an item (here no telemetry, and no session for a
    /// transcript) do not keep the newest attempt from being asked again, however many
    /// there are; a transcript is asked for only when the attempt has a session.
    #[test]
    fn uncollected_attempts_prefer_the_newest_and_skip_transcripts_without_a_session() {
        let conn = db();
        exec(
            &conn,
            &format!(
                "INSERT INTO nodes (name, created_at_ms) VALUES ('n', 1);
                 INSERT INTO tasks (id, created_at_ms) VALUES ('t', 1);
                 INSERT INTO agent_defs (hash, runtime, permissions, verdict_mode,
                                         definition_json, first_used_at_ms)
                 VALUES ('{}', 'codex', 'read-only', 'none', '{{}}', 1);",
                "0".repeat(64)
            ),
        );
        let stale = UNCOLLECTED_PER_ITEM.unsigned_abs() + 50;
        ended_attempts(&conn, 1, stale, false);
        ended_attempts(&conn, stale + 1, 1, true);
        // Every raw output arrived; telemetry and transcripts never do.
        exec(
            &conn,
            &format!(
                "INSERT INTO blobs (sha256, size, created_at_ms) VALUES ('{0}', 1, 1);
                 INSERT INTO artifacts (job, attempt, node, kind, name, sha256, size,
                                        created_at_ms)
                 SELECT job, attempt, node, 'raw_output', 'raw', '{0}', 1, 1 FROM attempts;",
                "1".repeat(64)
            ),
        );
        let missing = uncollected_attempts(&conn, "n", 3000, &CollectItem::ALL)
            .unwrap_or_else(|e| panic!("{e}"));
        let newest = missing.last().unwrap_or_else(|| panic!("nothing missing"));
        assert_eq!(newest.lease_epoch, stale + 1);
        assert_eq!(
            newest.items,
            vec![CollectItem::Transcript, CollectItem::Otel]
        );
        assert_eq!(missing.len(), 100);
        assert_eq!(missing[0].lease_epoch, stale + 2 - 100);
        assert!(
            missing[..99]
                .iter()
                .all(|m| m.items == vec![CollectItem::Otel]),
            "{missing:?}"
        );
    }
}
