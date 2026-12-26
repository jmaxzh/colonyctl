//! API views (`docs/api.md` §3): jobs, tasks, nodes, agents, steps and the board
//! snapshot, built from the database and the live node state.

use std::collections::BTreeMap;

use qarig_protocol::api::{
    AgentView, BOARD_FINISHED_JOBS_PER_TASK, BOARD_TASK_DAYS, BoardCounts, BoardSnapshot,
    ContinuesView, HubPause, JobUntrusted, JobUsage, JobUsageSource, JobView,
    MAX_FINAL_MESSAGE_BYTES, NodeView, Rejection, ResourceView, RuntimeView, StepView, StopInfo,
    TaskCounts, TaskView,
};
use qarig_protocol::domain::{
    Dispatcher, DispatcherKind, JobState, Outcome, Requirements, ResolvedAgentDef, RuntimeId,
    Verdict, WorkspaceSpec,
};
use qarig_protocol::ids::{
    AgentName, AttemptNo, JobId, NodeName, ResourceName, SessionId, TaskId, TurnId,
};
use qarig_protocol::node::{NodeInfo, PauseReason, RejectReason, ResourceState};
use qarig_protocol::steps::StepPayload;
use qarig_protocol::usage::TokenCounts;
use rusqlite::{Connection, OptionalExtension, params};

use crate::agents;
use crate::core::{Core, Fail};
use crate::files;
use crate::quota;
use crate::reports;
use crate::sched::{self, Needs, NodeCaps};
use crate::store;
use crate::tunnel;
use crate::util::{cut, i64_of, now_ms, parse_enum, ts, u32_of, u64_of};

const NOW_DOING_BYTES: usize = 200;

const JOB_SELECT: &str = "SELECT j.id, j.task, j.title, j.agent, j.runtime,
        coalesce((SELECT model FROM sessions s WHERE s.job = j.id AND s.attempt = j.attempts), j.model), j.state, j.outcome, j.verdict,
        j.verdict_summary, j.error, j.attempts, j.queued_at_ms, j.finished_at_ms, j.node_last_activity_ms,
        j.quiet_since_ms, a.node, a.node_outcome, a.node_started_at_ms, a.duration_ms, a.error, a.attempt,
        (SELECT clock_skew_ms FROM nodes n WHERE n.name = a.node), a.usage_reconciled,
        a.working_directory, j.target_node, a.git_commit, j.reviewed_verdict,
        j.continues_job, j.continues_new_session
    FROM jobs j LEFT JOIN attempts a ON a.job = j.id AND a.attempt = j.attempts";

struct JobRow {
    id: u64,
    task: String,
    title: String,
    agent: String,
    runtime: String,
    model: Option<String>,
    state: JobState,
    outcome: Option<Outcome>,
    verdict: Option<Verdict>,
    verdict_summary: Option<String>,
    error: Option<String>,
    attempts: u32,
    queued_at_ms: i64,
    finished_at_ms: Option<i64>,
    last_activity_ms: Option<i64>,
    quiet_since_ms: Option<i64>,
    node: Option<String>,
    node_outcome: Option<Outcome>,
    node_started_ms: Option<i64>,
    duration_ms: Option<i64>,
    attempt_error: Option<String>,
    attempt: Option<u32>,
    skew_ms: Option<i64>,
    usage_reconciled: Option<bool>,
    working_directory: Option<String>,
    target_node: Option<String>,
    git_commit: Option<String>,
    reviewed_verdict: Option<Verdict>,
    continues: Option<ContinuesView>,
}

fn job_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<JobRow> {
    let opt_enum = |i: usize| -> rusqlite::Result<Option<String>> { row.get(i) };
    Ok(JobRow {
        id: u64_of(row.get(0)?),
        task: row.get(1)?,
        title: row.get(2)?,
        agent: row.get(3)?,
        runtime: row.get(4)?,
        model: row.get(5)?,
        state: parse_enum(&row.get::<_, String>(6)?).unwrap_or(JobState::Queued),
        outcome: opt_enum(7)?.and_then(|s| parse_enum(&s)),
        verdict: opt_enum(8)?.and_then(|s| parse_enum(&s)),
        verdict_summary: row.get(9)?,
        error: row.get(10)?,
        attempts: u32_of(row.get(11)?),
        queued_at_ms: row.get(12)?,
        finished_at_ms: row.get(13)?,
        last_activity_ms: row.get(14)?,
        quiet_since_ms: row.get(15)?,
        node: row.get(16)?,
        node_outcome: opt_enum(17)?.and_then(|s| parse_enum(&s)),
        node_started_ms: row.get(18)?,
        duration_ms: row.get(19)?,
        attempt_error: row.get(20)?,
        attempt: row.get::<_, Option<i64>>(21)?.map(u32_of),
        skew_ms: row.get(22)?,
        usage_reconciled: row.get(23)?,
        working_directory: row.get(24)?,
        target_node: row.get(25)?,
        git_commit: row.get(26)?,
        reviewed_verdict: opt_enum(27)?.and_then(|s| parse_enum(&s)),
        continues: match row.get::<_, Option<i64>>(28)? {
            Some(job) => Some(ContinuesView {
                job: JobId::new(u64_of(job)),
                new_session: row.get::<_, Option<bool>>(29)?.unwrap_or(false),
            }),
            None => None,
        },
    })
}

/// One job's view.
pub(crate) fn job(core: &Core, conn: &Connection, id: u64) -> Result<Option<JobView>, Fail> {
    let sql = format!("{JOB_SELECT} WHERE j.id = ?1");
    let row = conn.query_row(&sql, [i64_of(id)], job_row).optional()?;
    row.map(|r| job_view(core, conn, r)).transpose()
}

/// Views of jobs matching a `WHERE` clause (on `j`), in the given order.
pub(crate) fn jobs_where(
    core: &Core,
    conn: &Connection,
    clause: &str,
    params: &[&dyn rusqlite::ToSql],
) -> Result<Vec<JobView>, Fail> {
    let sql = format!("{JOB_SELECT} {clause}");
    let mut stmt = conn.prepare(&sql)?;
    let rows: Vec<JobRow> = stmt.query_map(params, job_row)?.collect::<Result<_, _>>()?;
    rows.into_iter().map(|r| job_view(core, conn, r)).collect()
}

fn job_view(core: &Core, conn: &Connection, r: JobRow) -> Result<JobView, Fail> {
    let now = now_ms();
    let finished = r.state == JobState::Finished;
    let duration_ms = match (r.duration_ms, r.node_started_ms) {
        (Some(d), _) => Some(u64_of(d)),
        (None, Some(started)) if !finished => Some(u64_of(now + r.skew_ms.unwrap_or(0) - started)),
        _ => None,
    };
    let (now_doing, final_message, truncated) = match r.attempt {
        Some(attempt) => latest_text(conn, r.id, attempt)?,
        None => (None, None, false),
    };
    let waiting_for = if r.state == JobState::Queued {
        core.waiting.lock().ok().and_then(|w| w.get(&r.id).cloned())
    } else {
        None
    };
    Ok(JobView {
        id: JobId::new(r.id),
        task: TaskId::new(r.task),
        title: r.title,
        agent: AgentName::new(r.agent),
        runtime: r.runtime.parse().unwrap_or(RuntimeId::Codex),
        model: r.model,
        node: if r.state == JobState::Queued {
            None
        } else {
            r.node.map(NodeName::new)
        },
        target_node: r.target_node.map(NodeName::new),
        working_directory: r.working_directory,
        local: files::changes(conn, r.id, r.git_commit.as_deref())?,
        commit: r.git_commit,
        files: files::of_job(conn, r.id)?,
        state: r.state,
        outcome: r.outcome,
        node_outcome: r.node_outcome.filter(|o| Some(*o) != r.outcome),
        verdict: r.verdict,
        checks: reports::counts(
            conn,
            r.id,
            r.attempts,
            reports::Ended {
                finished,
                verdict: r.reviewed_verdict.or(r.verdict),
            },
        )?,
        question: if finished {
            None
        } else {
            crate::messages::open_question(core, conn, r.id)?
        },
        continues: r.continues,
        attempts: r.attempts,
        queued_at: ts(r.queued_at_ms),
        started_at: r.node_started_ms.map(ts),
        finished_at: r.finished_at_ms.map(ts),
        duration_ms,
        last_activity_at: r.last_activity_ms.map(ts),
        quiet_since: r.quiet_since_ms.map(ts),
        tokens: tokens(conn, r.id)?,
        usage: JobUsage {
            source: match r.attempt {
                Some(attempt) => usage_source(conn, r.id, attempt)?,
                None => JobUsageSource::None,
            },
            reconciled: r.usage_reconciled,
        },
        waiting_for,
        last_rejection: last_rejection(conn, r.id)?,
        stop: stop_info(conn, r.id)?,
        untrusted: JobUntrusted {
            now_doing,
            verdict_summary: r.verdict_summary,
            error: r.error.or(r.attempt_error),
            final_message,
            final_message_truncated: truncated,
        },
    })
}

/// The "now doing" line and the final message of an attempt.
fn latest_text(
    conn: &Connection,
    job: u64,
    attempt: u32,
) -> Result<(Option<String>, Option<String>, bool), Fail> {
    let latest: Option<String> = conn
        .query_row(
            "SELECT payload_json FROM steps WHERE job = ?1 AND attempt = ?2 ORDER BY seq DESC LIMIT 1",
            params![i64_of(job), attempt],
            |r| r.get(0),
        )
        .optional()?;
    let now_doing = latest
        .and_then(|j| serde_json::from_str::<StepPayload>(&j).ok())
        .and_then(|p| match p {
            StepPayload::ToolCall { title, .. } => Some(title),
            StepPayload::Message { markdown } => markdown.lines().next().map(str::to_owned),
            StepPayload::Thinking { text } => text.lines().next().map(str::to_owned),
            StepPayload::FileChange { path, .. } => Some(path),
            StepPayload::Error { message, .. } => Some(message),
            StepPayload::Lifecycle { event, .. } => Some(event),
            _ => None,
        })
        .map(|line| cut(&line, NOW_DOING_BYTES).0);
    // SQLite prefers the primary key here, and would read every step after the last message.
    let message: Option<String> = conn
        .query_row(
            "SELECT payload_json FROM steps INDEXED BY steps_messages
             WHERE job = ?1 AND attempt = ?2 AND kind = 'message' ORDER BY seq DESC LIMIT 1",
            params![i64_of(job), attempt],
            |r| r.get(0),
        )
        .optional()?;
    let (final_message, truncated) =
        match message.and_then(|j| serde_json::from_str::<StepPayload>(&j).ok()) {
            Some(StepPayload::Message { markdown }) => {
                let (text, truncated) = cut(&markdown, MAX_FINAL_MESSAGE_BYTES);
                (Some(text), truncated)
            }
            _ => (None, false),
        };
    Ok((now_doing, final_message, truncated))
}

/// Per attempt: the sum of authoritative usage records if any, otherwise the latest
/// cumulative totals; summed over the attempts.
fn tokens(conn: &Connection, job: u64) -> Result<Option<TokenCounts>, Fail> {
    let mut stmt = conn.prepare("SELECT attempt FROM attempts WHERE job = ?1 ORDER BY attempt")?;
    let attempts: Vec<i64> = stmt
        .query_map([i64_of(job)], |r| r.get(0))?
        .collect::<Result<_, _>>()?;
    let mut total: Option<TokenCounts> = None;
    for attempt in attempts {
        let authoritative: Option<(i64, i64, i64, i64, Option<i64>, i64)> = conn
            .query_row(
                "SELECT sum(input_uncached), sum(cache_read), sum(cache_write), sum(output), sum(reasoning), count(*)
                 FROM usage_requests WHERE job = ?1 AND attempt = ?2 AND role = 'authoritative'",
                params![i64_of(job), attempt],
                |r| {
                    Ok((
                        r.get::<_, Option<i64>>(0)?.unwrap_or(0),
                        r.get::<_, Option<i64>>(1)?.unwrap_or(0),
                        r.get::<_, Option<i64>>(2)?.unwrap_or(0),
                        r.get::<_, Option<i64>>(3)?.unwrap_or(0),
                        r.get(4)?,
                        r.get(5)?,
                    ))
                },
            )
            .optional()?
            .filter(|row| row.5 > 0);
        let counts = match authoritative {
            Some((input, read, write, output, reasoning, _)) => Some((input, read, write, output, reasoning)),
            None => conn
                .query_row(
                    "SELECT input_uncached, cache_read, cache_write, output, reasoning FROM usage_totals
                     WHERE job = ?1 AND attempt = ?2 ORDER BY node_at_ms DESC, id DESC LIMIT 1",
                    params![i64_of(job), attempt],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
                )
                .optional()?,
        };
        if let Some((input, read, write, output, reasoning)) = counts {
            let counts = TokenCounts {
                input_uncached: u64_of(input),
                cache_read: u64_of(read),
                cache_write: u64_of(write),
                output: u64_of(output),
                reasoning: reasoning.map(u64_of),
            };
            total = Some(match total {
                Some(t) => t + counts,
                None => counts,
            });
        }
    }
    Ok(total)
}

/// What an attempt's usage is made of: authoritative per-request records, else
/// cumulative totals, else nothing.
fn usage_source(conn: &Connection, job: u64, attempt: u32) -> Result<JobUsageSource, Fail> {
    let (per_request, totals): (bool, bool) = conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM usage_requests
                         WHERE job = ?1 AND attempt = ?2 AND role = 'authoritative'),
                EXISTS (SELECT 1 FROM usage_totals WHERE job = ?1 AND attempt = ?2)",
        params![i64_of(job), attempt],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    Ok(if per_request {
        JobUsageSource::PerRequest
    } else if totals {
        JobUsageSource::TotalsOnly
    } else {
        JobUsageSource::None
    })
}

fn last_rejection(conn: &Connection, job: u64) -> Result<Option<Rejection>, Fail> {
    Ok(conn
        .query_row(
            "SELECT node, attempt, reject_reason, reject_detail, coalesce(ended_at_ms, assigned_at_ms)
             FROM attempts WHERE job = ?1 AND phase = 'rejected' ORDER BY attempt DESC LIMIT 1",
            [i64_of(job)],
            |r| {
                Ok(Rejection {
                    node: NodeName::new(r.get::<_, String>(0)?),
                    attempt: AttemptNo::new(u32_of(r.get(1)?)),
                    reason: parse_enum(&r.get::<_, String>(2)?).unwrap_or(RejectReason::Unknown),
                    detail: r.get(3)?,
                    at: ts(r.get(4)?),
                })
            },
        )
        .optional()?)
}

fn stop_info(conn: &Connection, job: u64) -> Result<Option<StopInfo>, Fail> {
    Ok(conn
        .query_row(
            "SELECT requested_at_ms, requested_by, reason FROM stop_requests WHERE job = ?1
             ORDER BY id DESC LIMIT 1",
            [i64_of(job)],
            |r| {
                Ok(StopInfo {
                    requested_at: ts(r.get(0)?),
                    requested_by: r.get(1)?,
                    reason: r.get(2)?,
                })
            },
        )
        .optional()?)
}

/// One task's view.
pub(crate) fn task(conn: &Connection, id: &str) -> Result<Option<TaskView>, Fail> {
    let row = conn
        .query_row(
            "SELECT id, title, dispatcher_kind, dispatcher_session, dispatcher_turn, created_at_ms, last_activity_at_ms
             FROM tasks WHERE id = ?1",
            [id],
            task_row,
        )
        .optional()?;
    row.map(|t| task_view(conn, t)).transpose()
}

type TaskRow = (
    String,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
    i64,
    Option<i64>,
);

fn task_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<TaskRow> {
    Ok((
        r.get(0)?,
        r.get(1)?,
        r.get(2)?,
        r.get(3)?,
        r.get(4)?,
        r.get(5)?,
        r.get(6)?,
    ))
}

fn task_view(conn: &Connection, t: TaskRow) -> Result<TaskView, Fail> {
    let (id, title, kind, session, turn, created, activity) = t;
    let dispatcher = kind
        .and_then(|k| parse_enum::<DispatcherKind>(&k))
        .map(|kind| Dispatcher {
            kind,
            session_id: session.map(SessionId::new),
            turn_id: turn.map(TurnId::new),
        });
    let counts = task_counts(conn, &id)?;
    Ok(TaskView {
        id: TaskId::new(id),
        title,
        dispatcher,
        created_at: ts(created),
        last_activity_at: activity.map(ts),
        counts,
    })
}

fn task_counts(conn: &Connection, task: &str) -> Result<TaskCounts, Fail> {
    let mut counts = TaskCounts::default();
    let mut stmt = conn.prepare(
        "SELECT state, outcome, coalesce(reviewed_verdict, verdict) AS shown, quiet_since_ms IS NOT NULL, count(*)
           FROM jobs WHERE task = ?1 GROUP BY state, outcome, shown, quiet_since_ms IS NOT NULL",
    )?;
    let rows = stmt.query_map([task], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, Option<String>>(1)?,
            r.get::<_, Option<String>>(2)?,
            r.get::<_, i64>(3)? != 0,
            u32_of(r.get(4)?),
        ))
    })?;
    for row in rows {
        let (state, outcome, verdict, quiet, n) = row?;
        counts.total += n;
        match state.as_str() {
            "queued" => counts.queued += n,
            "finished" => {
                counts.finished += n;
                if let Some(outcome) = outcome.and_then(|o| parse_enum::<Outcome>(&o)) {
                    *counts.by_outcome.entry(outcome).or_default() += n;
                }
                if let Some(verdict) = verdict.and_then(|v| parse_enum::<Verdict>(&v)) {
                    *counts.by_verdict.entry(verdict).or_default() += n;
                }
            }
            _ => {
                counts.active += n;
                if quiet && state == "running" {
                    counts.quiet += n;
                }
            }
        }
    }
    Ok(counts)
}

/// Tasks ordered by most recent activity, with an opaque cursor.
pub(crate) fn tasks_page(
    conn: &Connection,
    session: Option<&str>,
    before: Option<(i64, String)>,
    limit: u32,
) -> Result<(Vec<TaskView>, Option<String>), Fail> {
    let (before_ms, before_id) = before.unwrap_or((i64::MAX, String::new()));
    let mut stmt = conn.prepare(
        "SELECT id, title, dispatcher_kind, dispatcher_session, dispatcher_turn, created_at_ms, last_activity_at_ms
         FROM tasks
         WHERE (?1 IS NULL OR dispatcher_session = ?1)
           AND (coalesce(last_activity_at_ms, created_at_ms) < ?2
                OR (coalesce(last_activity_at_ms, created_at_ms) = ?2 AND (?3 = '' OR id < ?3)))
         ORDER BY coalesce(last_activity_at_ms, created_at_ms) DESC, id DESC
         LIMIT ?4",
    )?;
    let rows: Vec<TaskRow> = stmt
        .query_map(
            params![session, before_ms, before_id, i64::from(limit) + 1],
            task_row,
        )?
        .collect::<Result<_, _>>()?;
    let more = rows.len() > limit as usize;
    let rows: Vec<TaskRow> = rows.into_iter().take(limit as usize).collect();
    let next = if more {
        rows.last()
            .map(|t| format!("{}:{}", t.6.unwrap_or(t.5), t.0))
    } else {
        None
    };
    let views = rows
        .into_iter()
        .map(|t| task_view(conn, t))
        .collect::<Result<_, _>>()?;
    Ok((views, next))
}

/// Every node's view.
pub(crate) fn nodes(core: &Core, conn: &Connection) -> Result<Vec<NodeView>, Fail> {
    let hub_paused = !store::reconcile_pending(conn)?.is_empty();
    let mut stmt =
        conn.prepare("SELECT name FROM nodes WHERE forgotten_at_ms IS NULL ORDER BY name")?;
    let names: Vec<String> = stmt
        .query_map([], |r| r.get(0))?
        .collect::<Result<_, _>>()?;
    let mut out = Vec::new();
    for name in names {
        if let Some(view) = node_view(core, conn, &name, hub_paused)? {
            out.push(view);
        }
    }
    Ok(out)
}

/// One node's view; `None` for a node that is not registered, also a forgotten one.
pub(crate) fn node(core: &Core, conn: &Connection, name: &str) -> Result<Option<NodeView>, Fail> {
    let hub_paused = !store::reconcile_pending(conn)?.is_empty();
    node_view(core, conn, name, hub_paused)
}

/// One node's view; `hub_paused` while the hub waits to reconcile with nodes that showed it
/// lost state, when no node takes new work.
fn node_view(
    core: &Core,
    conn: &Connection,
    name: &str,
    hub_paused: bool,
) -> Result<Option<NodeView>, Fail> {
    type NodeRow = (
        bool,
        bool,
        Option<String>,
        Option<String>,
        Option<i64>,
        i64,
        bool,
    );
    let row: Option<NodeRow> = conn
        .query_row(
            "SELECT local, accepts_new_work, paused_reason, info_json, last_seen_at_ms,
                    (SELECT count(*) FROM attempts a WHERE a.node = n.name AND a.phase IN ('assigned', 'launching', 'running', 'stopping')),
                    draining
             FROM nodes n WHERE name = ?1 AND forgotten_at_ms IS NULL",
            [name],
            |r| {
                Ok((
                    r.get::<_, i64>(0)? != 0,
                    r.get::<_, i64>(1)? != 0,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                    r.get::<_, i64>(6)? != 0,
                ))
            },
        )
        .optional()?;
    let Some((local, accepts, own_pause, info_json, last_seen, running, draining)) = row else {
        return Ok(None);
    };
    let info: Option<NodeInfo> = info_json.and_then(|j| serde_json::from_str(&j).ok());
    let mut leased: BTreeMap<String, u64> = BTreeMap::new();
    let mut stmt = conn
        .prepare("SELECT resource, job FROM leases WHERE node = ?1 AND released_at_ms IS NULL")?;
    for row in stmt.query_map([name], |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
    })? {
        let (resource, job) = row?;
        leased.insert(resource, u64_of(job));
    }
    let caps = sched::node_caps(core, name.to_owned(), local, info.clone());
    let (online_since, live_resources, rate_limits, quota) = {
        let live = core.live();
        match live.get(name) {
            Some(n) => (
                n.conn.as_ref().map(|conn| conn.online_since_ms),
                n.resources.clone(),
                n.rate_limits.clone(),
                quota::views(n.quota(now_ms())),
            ),
            None => (None, Vec::new(), Vec::new(), Vec::new()),
        }
    };
    let online = online_since.is_some();
    let resources = info
        .as_ref()
        .map(|i| {
            i.resources
                .iter()
                .map(|r| {
                    let live = live_resources.iter().find(|s| s.name == r.name);
                    let leased_by = leased.get(r.name.as_str()).copied();
                    ResourceView {
                        name: ResourceName::new(r.name.as_str()),
                        state: live.map_or(ResourceState::Unknown, |s| s.state),
                        held_by: live.and_then(|s| s.held_by).or(leased_by.map(JobId::new)),
                        locked: live.is_some_and(|s| s.locked),
                    }
                })
                .collect()
        })
        .unwrap_or_default();
    Ok(Some(NodeView {
        name: NodeName::new(name),
        os: info.as_ref().map(|i| i.os.name.clone()),
        platform: info.as_ref().and_then(|i| i.os.platform),
        online,
        local,
        priority: caps.priority,
        max_parallel: info.as_ref().map_or(0, |i| i.max_parallel),
        commands: info.as_ref().is_some_and(|i| i.commands),
        running: u32_of(running),
        accepts_new_work: online && accepts && !draining && !hub_paused,
        paused_reason: if hub_paused {
            Some(PauseReason::Reconciling)
        } else if online {
            own_pause.and_then(|p| parse_enum(&p))
        } else {
            None
        },
        draining,
        tunnel: tunnel::view(core, name, online_since),
        labels: caps.labels,
        resources,
        runtimes: info
            .as_ref()
            .map(|i| {
                i.runtimes
                    .iter()
                    .map(|r| RuntimeView {
                        runtime: r.runtime.clone(),
                        installed: r.installed,
                        version: r.version.clone(),
                        logged_in: r.logged_in,
                        billing_mode: r.billing_mode.clone(),
                        models: r.models.clone(),
                        automatic_model: r.automatic_model.clone(),
                    })
                    .collect()
            })
            .unwrap_or_default(),
        rate_limits,
        quota,
        last_seen_at: last_seen.map(ts),
    }))
}

/// Every agent's view, with the hash of the definition as currently configured.
pub(crate) fn agents(core: &Core) -> Result<Vec<AgentView>, Fail> {
    let connected: Vec<NodeCaps> = {
        let caps = core.read(|conn| sched::load_caps(core, conn))?;
        let live = core.live();
        caps.into_iter()
            .filter(|node| live.get(&node.name).is_some_and(|n| n.online()))
            .collect()
    };
    let mut out = Vec::new();
    for (name, def) in &core.config.agents {
        let built = match agents::build(&core.config, &core.data_dir, name) {
            Ok(built) => {
                if let Ok(mut hashes) = core.agent_hashes.lock() {
                    hashes.insert(name.to_string(), built.snapshot.hash);
                }
                Some((built.snapshot.hash, Some(built.snapshot.definition)))
            }
            Err(e) => {
                tracing::warn!(agent = %name, error = %e, "cannot build the agent's snapshot");
                core.agent_hashes
                    .lock()
                    .ok()
                    .and_then(|h| h.get(name.as_str()).copied())
                    .map(|hash| (hash, None))
            }
        };
        let Some((definition_hash, definition)) = built else {
            continue;
        };
        out.push(AgentView {
            name: name.clone(),
            description: def.description.clone(),
            runtime: def.runtime.clone(),
            model: def.model.clone(),
            effort: def.effort.clone(),
            skills: def.skills.clone(),
            mcp: def.mcp.clone(),
            permissions: def.permissions,
            requires: def.requires.clone(),
            verdict: def.verdict,
            nodes: connected
                .iter()
                .filter(|node| {
                    definition
                        .as_ref()
                        .is_some_and(|definition| can_run(node, definition, &def.requires))
                })
                .map(|node| NodeName::new(node.name.clone()))
                .collect(),
            definition_hash,
        });
    }
    Ok(out)
}

/// Whether a node can run jobs of a definition, wherever they work.
fn can_run(node: &NodeCaps, def: &ResolvedAgentDef, requires: &Requirements) -> bool {
    let anywhere = WorkspaceSpec::Directory {
        path: String::new(),
    };
    let mut needs = Needs::new(def, requires.clone(), &anywhere, None);
    needs.directory = None;
    let logged_out = node.info.as_ref().is_some_and(|info| {
        info.runtimes
            .iter()
            .any(|r| r.runtime == def.runtime && r.logged_in == Some(false))
    });
    !logged_out && sched::failed_requirements(node, &needs).is_empty()
}

/// Steps of an attempt.
pub(crate) fn step_rows(
    conn: &Connection,
    job: u64,
    attempt: u32,
    after_seq: Option<u64>,
    tail: Option<u32>,
    kinds: &[String],
    limit: u32,
) -> Result<(Vec<StepView>, bool), Fail> {
    let kinds_json = serde_json::to_string(kinds)?;
    let filter =
        "job = ?1 AND attempt = ?2 AND (?3 = '[]' OR kind IN (SELECT value FROM json_each(?3)))";
    let rows: Vec<(i64, i64, i64, String)> = if let Some(tail) = tail {
        let sql = format!(
            "SELECT seq, node_time_ms, truncated, payload_json FROM
               (SELECT * FROM steps WHERE {filter} ORDER BY seq DESC LIMIT ?4) ORDER BY seq"
        );
        let mut stmt = conn.prepare(&sql)?;
        stmt.query_map(
            params![i64_of(job), attempt, kinds_json, i64::from(tail.min(limit))],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )?
        .collect::<Result<_, _>>()?
    } else {
        let sql = format!(
            "SELECT seq, node_time_ms, truncated, payload_json FROM steps
             WHERE {filter} AND seq > ?4 ORDER BY seq LIMIT ?5"
        );
        let mut stmt = conn.prepare(&sql)?;
        stmt.query_map(
            params![
                i64_of(job),
                attempt,
                kinds_json,
                i64_of(after_seq.unwrap_or(0)),
                i64::from(limit) + 1
            ],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )?
        .collect::<Result<_, _>>()?
    };
    let more = tail.is_none() && rows.len() > limit as usize;
    let steps = rows
        .into_iter()
        .take(limit as usize)
        .filter_map(|(seq, node_time, truncated, payload)| {
            serde_json::from_str::<StepPayload>(&payload)
                .ok()
                .map(|payload| StepView {
                    job: JobId::new(job),
                    attempt: AttemptNo::new(attempt),
                    seq: u64_of(seq),
                    node_time: ts(node_time),
                    truncated: truncated != 0,
                    untrusted: payload,
                })
        })
        .collect();
    Ok((steps, more))
}

/// One step's view.
pub(crate) fn step(
    conn: &Connection,
    job: u64,
    attempt: u32,
    seq: u64,
) -> Result<Option<StepView>, Fail> {
    let row: Option<(i64, i64, String)> = conn
        .query_row(
            "SELECT node_time_ms, truncated, payload_json FROM steps WHERE job = ?1 AND attempt = ?2 AND seq = ?3",
            params![i64_of(job), attempt, i64_of(seq)],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    Ok(row.and_then(|(node_time, truncated, payload)| {
        serde_json::from_str::<StepPayload>(&payload)
            .ok()
            .map(|payload| StepView {
                job: JobId::new(job),
                attempt: AttemptNo::new(attempt),
                seq,
                node_time: ts(node_time),
                truncated: truncated != 0,
                untrusted: payload,
            })
    }))
}

/// The board's top-bar counts.
pub(crate) fn counts(conn: &Connection) -> Result<BoardCounts, Fail> {
    let day_ago = now_ms() - 24 * 3600 * 1000;
    Ok(conn.query_row(
        "SELECT
            (SELECT count(*) FROM jobs WHERE state IN ('assigned', 'running', 'stopping') AND state <> 'finished'),
            (SELECT count(*) FROM jobs WHERE state = 'running' AND state <> 'finished' AND quiet_since_ms IS NOT NULL),
            (SELECT count(*) FROM jobs WHERE state = 'queued' AND state <> 'finished'),
            (SELECT count(*) FROM jobs WHERE state = 'finished' AND finished_at_ms >= ?1
                AND (outcome NOT IN ('completed', 'stopped') OR coalesce(reviewed_verdict, verdict) = 'failed'))",
        [day_ago],
        |r| {
            Ok(BoardCounts {
                running: u32_of(r.get(0)?),
                quiet: u32_of(r.get(1)?),
                queued: u32_of(r.get(2)?),
                failed_today: u32_of(r.get(3)?),
            })
        },
    )?)
}

/// The board snapshot (`docs/api.md` §5).
pub(crate) fn board(core: &Core, conn: &Connection) -> Result<BoardSnapshot, Fail> {
    let since = now_ms() - i64::from(BOARD_TASK_DAYS) * 24 * 3600 * 1000;
    let mut stmt = conn.prepare(
        "SELECT id, title, dispatcher_kind, dispatcher_session, dispatcher_turn, created_at_ms, last_activity_at_ms
         FROM tasks t
         WHERE coalesce(last_activity_at_ms, created_at_ms) >= ?1
            OR EXISTS (SELECT 1 FROM jobs j WHERE j.task = t.id AND j.state <> 'finished')
         ORDER BY coalesce(last_activity_at_ms, created_at_ms) DESC, id DESC",
    )?;
    let rows: Vec<TaskRow> = stmt
        .query_map([since], task_row)?
        .collect::<Result<_, _>>()?;
    let mut tasks = Vec::new();
    let mut jobs = Vec::new();
    for row in rows {
        let id = row.0.clone();
        tasks.push(task_view(conn, row)?);
        jobs.extend(jobs_where(
            core,
            conn,
            "WHERE j.task = ?1 AND j.state <> 'finished' ORDER BY j.id DESC",
            &[&id],
        )?);
        let limit = i64::try_from(BOARD_FINISHED_JOBS_PER_TASK).unwrap_or(3);
        jobs.extend(jobs_where(
            core,
            conn,
            "WHERE j.task = ?1 AND j.state = 'finished' ORDER BY j.finished_at_ms DESC, j.id DESC LIMIT ?2",
            &[&id, &limit],
        )?);
    }
    Ok(BoardSnapshot {
        generated_at: ts(now_ms()),
        quiet_after_s: core.config.hub.quiet_after_s,
        counts: counts(conn)?,
        tasks,
        jobs,
        nodes: nodes(core, conn)?,
        hub_paused: hub_pause(conn)?,
        storage_warnings: crate::blobs::storage_warnings(core, conn)?,
    })
}

/// The hub's pause, while it waits to reconcile with nodes that showed it lost state.
pub(crate) fn hub_pause(conn: &Connection) -> Result<Option<HubPause>, Fail> {
    let pending = store::reconcile_pending(conn)?;
    let Some(since) = pending.iter().map(|p| p.since_ms).min() else {
        return Ok(None);
    };
    Ok(Some(HubPause {
        nodes: pending.into_iter().map(|p| NodeName::new(p.node)).collect(),
        since: ts(since),
    }))
}
