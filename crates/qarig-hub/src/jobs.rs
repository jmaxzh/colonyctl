//! Dispatch, stop and cancel (`docs/api.md` §3.1, §3.3).

use qarig_protocol::api::{
    DispatchRequest, DispatchResponse, ErrorDetail, JobActionResponse, StopRequest,
};
use qarig_protocol::domain::{Dispatcher, JobState, Outcome, WorkspaceSpec};
use qarig_protocol::ids::{AttemptNo, JobId, LeaseEpoch, NodeName, TaskId};
use qarig_protocol::node::limits::{MAX_FRAME_BYTES, MAX_PROMPT_BYTES};
use qarig_protocol::node::{FrameError, HubFrame, JobKey, StartJob, StopReason, encode_frame};
use rusqlite::{Connection, OptionalExtension, params};

use crate::agents::{self, Built};
use crate::blobs;
use crate::core::{Core, Effects, Fail};
use crate::reports;
use crate::sched::{self, Needs};
use crate::store::{self, Ending};
use crate::util::{cut, enum_str, i64_of, now_ms, u64_of};
use crate::views;

/// The longest default title taken from the prompt's first line.
const TITLE_BYTES: usize = 200;

/// The longest `ref` of a `git_worktree` workspace.
const MAX_REF_BYTES: usize = 255;

/// The result of a dispatch: the response and whether a new job was created.
pub(crate) struct Dispatched {
    /// The response body.
    pub response: DispatchResponse,
    /// `false` when the request was deduplicated.
    pub created: bool,
}

fn dedupe(
    conn: &Connection,
    request: &DispatchRequest,
    hash: &str,
) -> Result<Option<Dispatched>, Fail> {
    let Some(key) = &request.client_request_id else {
        return Ok(None);
    };
    let row: Option<(String, i64)> = conn
        .query_row(
            "SELECT request_sha256, job FROM client_requests WHERE client_request_id = ?1",
            [key.as_str()],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let Some((stored, job)) = row else {
        return Ok(None);
    };
    if stored != hash {
        return Err(Fail::api(
            ErrorDetail::Conflict {
                job: Some(JobId::new(u64_of(job))),
            },
            "this clientRequestId was used for a different request",
        ));
    }
    let core = store::job(conn, u64_of(job))?
        .ok_or_else(|| Fail::Other("client request without its job".to_owned()))?;
    Ok(Some(Dispatched {
        response: DispatchResponse {
            job: JobId::new(core.id),
            task: TaskId::new(core.task),
            state: core.state,
            deduplicated: true,
        },
        created: false,
    }))
}

/// Dispatches a named agent.
pub(crate) fn dispatch(core: &Core, request: DispatchRequest) -> Result<Dispatched, Fail> {
    let hash = request.idempotency_hash()?.to_hex();
    if let Some(found) = core.read(|conn| dedupe(conn, &request, &hash))? {
        return Ok(found);
    }
    if request.prompt.len() > MAX_PROMPT_BYTES {
        return Err(Fail::api(
            ErrorDetail::PayloadTooLarge {
                limit: MAX_PROMPT_BYTES as u64,
            },
            format!("the prompt exceeds {MAX_PROMPT_BYTES} bytes"),
        ));
    }
    if request.timeout_s == Some(0) {
        return Err(Fail::invalid(
            Some("timeoutS"),
            "timeoutS must be at least 1",
        ));
    }
    reports::check_specs(&request.checks)?;
    // The node checks the ref with git; this only keeps out what no ref can be.
    if let WorkspaceSpec::GitWorktree {
        git_ref: Some(git_ref),
        ..
    } = &request.workspace
        && (git_ref.is_empty() || git_ref.len() > MAX_REF_BYTES)
    {
        return Err(Fail::invalid(
            Some("workspace"),
            format!("`ref` must have 1 to {MAX_REF_BYTES} bytes"),
        ));
    }
    let Some(def) = core.config.agents.get(&request.agent) else {
        return Err(Fail::api(
            ErrorDetail::UnknownAgent {
                agent: request.agent.clone(),
                known: core.config.agents.keys().cloned().collect(),
            },
            format!("unknown agent `{}`", request.agent),
        ));
    };
    let requires = def
        .requires
        .merged(&request.requires)
        .map_err(|e| Fail::invalid(Some("requires"), e.to_string()))?;
    let built: Built =
        agents::build(&core.config, &core.data_dir, &request.agent).map_err(Fail::Other)?;
    if let Ok(mut hashes) = core.agent_hashes.lock() {
        hashes.insert(request.agent.to_string(), built.snapshot.hash);
    }
    let mut needs = Needs::new(
        &built.snapshot.definition,
        requires.clone(),
        &request.workspace,
        request.node.as_ref().map(NodeName::as_str),
    );
    needs.checks = !request.checks.is_empty();
    let timeout_s = request.timeout_s.or(core.config.hub.default_timeout_s);
    check_frame_size(&request, &built, &requires, timeout_s)?;
    let now = now_ms();
    core.write(|tx, fx| {
        if let Some(found) = dedupe(tx, &request, &hash)? {
            return Ok(found);
        }
        let caps = sched::load_caps(core, tx)?;
        if let Some(missing) = sched::unsatisfiable(&caps, &needs) {
            return Err(Fail::api(
                ErrorDetail::UnsatisfiableRequirements { missing },
                "no node can satisfy the job's requirements",
            ));
        }
        let unfinished: i64 =
            tx.query_row("SELECT count(*) FROM jobs WHERE state <> 'finished'", [], |r| r.get(0))?;
        let limit = core.config.hub.max_unfinished_jobs;
        if u64_of(unfinished) >= u64::from(limit) {
            return Err(Fail::api(
                ErrorDetail::JobLimit { limit },
                format!("the hub already has {limit} unfinished jobs"),
            ));
        }
        let job_id = store::next_counter(tx, "job")?;
        let task = request
            .task
            .clone()
            .or_else(|| request.dispatcher.default_task_id())
            .unwrap_or_else(|| TaskId::new(format!("{}:job-{job_id}", request.dispatcher.kind)));
        let task_limit = core.config.hub.max_unfinished_jobs_per_task;
        let task_unfinished: i64 = tx.query_row(
            "SELECT count(*) FROM jobs WHERE task = ?1 AND state <> 'finished'",
            [task.as_str()],
            |r| r.get(0),
        )?;
        if u64_of(task_unfinished) >= u64::from(task_limit) {
            return Err(Fail::api(
                ErrorDetail::TaskJobLimit {
                    task: task.clone(),
                    limit: task_limit,
                },
                format!("task {task} already has {task_limit} unfinished jobs"),
            ));
        }
        for bundle in &built.bundles {
            blobs::store_own(&core.data_dir, tx, &bundle.sha256, &bundle.bytes)?;
        }
        tx.execute(
            "INSERT INTO tasks (id, title, dispatcher_kind, dispatcher_session, dispatcher_turn, created_at_ms, last_activity_at_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?6) ON CONFLICT (id) DO NOTHING",
            params![
                task.as_str(),
                request.task_title,
                enum_str(&request.dispatcher.kind),
                request.dispatcher.session_id.as_ref().map(|s| s.as_str()),
                request.dispatcher.turn_id.as_ref().map(|t| t.as_str()),
                now
            ],
        )?;
        let snapshot = &built.snapshot;
        let def = &snapshot.definition;
        tx.execute(
            "INSERT INTO agent_defs (hash, runtime, model, effort, permissions, verdict_mode, definition_json, first_used_at_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8) ON CONFLICT (hash) DO NOTHING",
            params![
                snapshot.hash.to_hex(),
                def.runtime.to_string(),
                def.model,
                def.effort.as_ref().map(|e| e.as_str()),
                enum_str(&def.permissions),
                enum_str(&def.verdict),
                serde_json::to_string(def)?,
                now
            ],
        )?;
        let title = request.title.clone().unwrap_or_else(|| default_title(&request.prompt));
        tx.execute(
            "INSERT INTO jobs (id, task, title, agent, agent_def, runtime, model, prompt, workspace_json, requires_json,
                               timeout_s, dispatcher_kind, dispatcher_session, dispatcher_turn, state, queued_at_ms, target_node, job_key)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, 'queued', ?15, ?16, ?17)",
            params![
                i64_of(job_id),
                task.as_str(),
                title,
                request.agent.as_str(),
                snapshot.hash.to_hex(),
                def.runtime.to_string(),
                def.model,
                request.prompt,
                serde_json::to_string(&request.workspace)?,
                serde_json::to_string(&requires)?,
                timeout_s.map(i64_of),
                enum_str(&request.dispatcher.kind),
                request.dispatcher.session_id.as_ref().map(|s| s.as_str()),
                request.dispatcher.turn_id.as_ref().map(|t| t.as_str()),
                now,
                needs.node,
                JobKey::random().to_hex()
            ],
        )?;
        reports::store_specs(tx, job_id, &request.checks)?;
        if let Some(key) = &request.client_request_id {
            tx.execute(
                "INSERT INTO client_requests (client_request_id, request_sha256, job, created_at_ms) VALUES (?1, ?2, ?3, ?4)",
                params![key.as_str(), hash, i64_of(job_id), now],
            )?;
        }
        store::touch_task(tx, task.as_str(), now)?;
        store::log_event(tx, "job", &job_id.to_string(), "queued", None, now)?;
        fx.job(job_id);
        fx.kick = true;
        Ok(Dispatched {
            response: DispatchResponse {
                job: JobId::new(job_id),
                task,
                state: JobState::Queued,
                deduplicated: false,
            },
            created: true,
        })
    })
}

fn default_title(prompt: &str) -> String {
    let line = prompt
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("");
    cut(line, TITLE_BYTES).0
}

/// Refuses a dispatch whose `start_job` would exceed the frame limit.
fn check_frame_size(
    request: &DispatchRequest,
    built: &Built,
    requires: &qarig_protocol::domain::Requirements,
    timeout_s: Option<u64>,
) -> Result<(), Fail> {
    let frame = HubFrame::StartJob(StartJob {
        job: JobId::new(u64::MAX),
        task: request
            .task
            .clone()
            .unwrap_or_else(|| TaskId::new("x".repeat(256))),
        attempt: AttemptNo::new(u32::MAX),
        lease_epoch: LeaseEpoch::new(u64::MAX),
        job_key: Some(JobKey::from_bytes([0xff; 16])),
        agent: built.snapshot.clone(),
        workspace: request.workspace.clone(),
        prompt: request.prompt.clone(),
        checks: request.checks.clone(),
        bundles: built.bundle_refs(),
        resources: requires.resources.clone(),
        timeout_s,
    });
    match encode_frame(&frame) {
        Ok(_) => Ok(()),
        Err(FrameError::TooLarge { .. }) => Err(Fail::api(
            ErrorDetail::PayloadTooLarge {
                limit: MAX_FRAME_BYTES as u64,
            },
            "the job's start_job frame would exceed 1 MiB (instructions and prompt too long)",
        )),
        Err(e) => Err(Fail::Other(e.to_string())),
    }
}

/// Who asks to stop or cancel, as recorded.
fn requested_by(request: &StopRequest, board: bool) -> String {
    if board {
        return "board".to_owned();
    }
    match &request.by {
        Some(Dispatcher {
            kind,
            session_id: Some(session),
            ..
        }) => format!("{kind}:{session}"),
        Some(Dispatcher { kind, .. }) => kind.to_string(),
        None => "api".to_owned(),
    }
}

/// `POST /api/v1/jobs/{job}/stop`.
pub(crate) fn stop(
    core: &Core,
    job: u64,
    request: &StopRequest,
    board: bool,
) -> Result<JobActionResponse, Fail> {
    let now = now_ms();
    let by = requested_by(request, board);
    let grace = core.config.hub.stop_grace_s;
    let changed = core.write(|tx, fx| {
        let Some(found) = store::job(tx, job)? else {
            return Err(Fail::not_found("job", job));
        };
        let record = |attempt: Option<u32>, effect: Option<&str>| -> Result<(), Fail> {
            tx.execute(
                "INSERT INTO stop_requests (job, attempt, action, reason_code, requested_by, reason, requested_at_ms,
                                            sent_at_ms, resolved_at_ms, effect)
                 VALUES (?1, ?2, 'stop', 'requested', ?3, ?4, ?5, ?6, ?7, ?8)",
                params![
                    i64_of(job),
                    attempt,
                    by,
                    request.reason,
                    now,
                    attempt.map(|_| now),
                    effect.map(|_| now),
                    effect
                ],
            )?;
            Ok(())
        };
        match found.state {
            JobState::Finished => {
                record(None, Some("already_finished"))?;
                Ok(false)
            }
            JobState::Stopping => {
                record(None, Some("no_change"))?;
                Ok(false)
            }
            JobState::Queued => {
                record(None, None)?;
                store::finish_job(tx, fx, job, Outcome::Stopped, &Ending::default(), now)?;
                Ok(true)
            }
            JobState::Assigned | JobState::Running => {
                let live = store::live_attempts_of_job(tx, job)?;
                let Some(attempt) = live.iter().max_by_key(|a| a.attempt) else {
                    record(None, None)?;
                    store::finish_job(tx, fx, job, Outcome::Stopped, &Ending::default(), now)?;
                    return Ok(true);
                };
                record(Some(attempt.attempt), None)?;
                tx.execute(
                    "UPDATE attempts SET phase = 'stopping', stop_requested = 1 WHERE job = ?1 AND attempt = ?2",
                    params![i64_of(job), attempt.attempt],
                )?;
                store::set_job_state(tx, fx, job, JobState::Stopping, now)?;
                fx.send(
                    &attempt.node,
                    store::stop_job_frame(job, attempt.attempt, attempt.lease_epoch, StopReason::Requested, grace),
                );
                Ok(true)
            }
        }
    })?;
    action_response(core, job, changed)
}

/// `POST /api/v1/jobs/{job}/cancel`: queued jobs only.
pub(crate) fn cancel(
    core: &Core,
    job: u64,
    request: &StopRequest,
    board: bool,
) -> Result<JobActionResponse, Fail> {
    let now = now_ms();
    let by = requested_by(request, board);
    let changed = core.write(|tx, fx: &mut Effects| {
        let Some(found) = store::job(tx, job)? else {
            return Err(Fail::not_found("job", job));
        };
        match found.state {
            JobState::Finished => Ok(false),
            JobState::Queued => {
                store::finish_job(tx, fx, job, Outcome::Stopped, &Ending::default(), now)?;
                tx.execute(
                    "INSERT INTO stop_requests (job, action, reason_code, requested_by, reason, requested_at_ms,
                                                resolved_at_ms, effect)
                     VALUES (?1, 'cancel', 'requested', ?2, ?3, ?4, ?4, 'cancelled')",
                    params![i64_of(job), by, request.reason, now],
                )?;
                Ok(true)
            }
            _ => Err(Fail::api(
                ErrorDetail::Conflict {
                    job: Some(JobId::new(job)),
                },
                "the job is no longer queued; use stop",
            )),
        }
    })?;
    action_response(core, job, changed)
}

fn action_response(core: &Core, job: u64, changed: bool) -> Result<JobActionResponse, Fail> {
    let view = core
        .read(|conn| views::job(core, conn, job))?
        .ok_or_else(|| Fail::not_found("job", job))?;
    Ok(JobActionResponse { job: view, changed })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn titles_come_from_the_first_line() {
        assert_eq!(
            default_title("\n  Test the login.\nDetails"),
            "Test the login."
        );
        assert_eq!(default_title(""), "");
        assert_eq!(default_title(&"x".repeat(500)).len(), TITLE_BYTES);
    }
}
