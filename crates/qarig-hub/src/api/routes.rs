//! Route handlers of `docs/api.md` §3.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use axum::Json;
use axum::body::{Body, Bytes};
use axum::extract::{Extension, Path, Query, State};
use axum::http::{HeaderMap, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use qarig_protocol::Sha256Digest;
use qarig_protocol::api::{
    AddNodeRequest, ContinueRequest, DispatchRequest, ErrorDetail, HEALTH_CHALLENGE_PARAM,
    HubChallenge, JobList, ListJobsQuery, ListTasksQuery, NodeActionRequest, ReviewCheckRequest,
    RunRequest, SendMessageRequest, StepList, StepsQuery, StopRequest, TaskList, UploadQuery,
    UploadStatus, WaitMode, WaitRequest, WaitRequestError, WaitResponse, hub_proof,
};
use qarig_protocol::domain::JobState;
use qarig_protocol::ids::JobId;
use qarig_protocol::node::blob::{BlobState, BlobStatus};
use serde::de::DeserializeOwned;

use super::{ApiFail, Caller};
use crate::core::{Core, Fail, wait_shutdown};
use crate::util::now_ms;
use crate::util::{enum_str, i64_of};
use crate::{blobs, files, jobs, nodes, reports, views};

type ApiResult<T> = Result<T, ApiFail>;

/// The default and largest page of jobs and tasks.
const DEFAULT_PAGE: u32 = 50;
const MAX_PAGE: u32 = 500;
/// The default and largest page of steps.
const DEFAULT_STEPS: u32 = 200;
const MAX_STEPS: u32 = 1000;

/// Parses a JSON body, naming the offending field when serde does.
fn parse_body<T: DeserializeOwned>(body: &Bytes) -> ApiResult<T> {
    serde_json::from_slice(body).map_err(|e| {
        let message = e.to_string();
        let field = ["unknown field `", "missing field `"]
            .iter()
            .find_map(|prefix| message.split(prefix).nth(1))
            .and_then(|rest| rest.split('`').next())
            .map(str::to_owned);
        ApiFail::new(
            ErrorDetail::InvalidRequest { field },
            format!("invalid request body: {message}"),
        )
    })
}

fn parse_query<T: DeserializeOwned>(uri: &Uri) -> ApiResult<T> {
    Query::<T>::try_from_uri(uri)
        .map(|Query(q)| q)
        .map_err(|e| {
            ApiFail::new(
                ErrorDetail::InvalidRequest { field: None },
                format!("invalid query: {e}"),
            )
        })
}

fn page(limit: Option<u32>, default: u32, max: u32) -> ApiResult<u32> {
    match limit {
        None => Ok(default),
        Some(0) => Err(ApiFail::new(
            ErrorDetail::InvalidRequest {
                field: Some("limit".into()),
            },
            "limit must be at least 1",
        )),
        Some(n) if n > max => Err(ApiFail::new(
            ErrorDetail::InvalidRequest {
                field: Some("limit".into()),
            },
            format!("limit must be at most {max}"),
        )),
        Some(n) => Ok(n),
    }
}

fn job_id(text: &str) -> ApiResult<u64> {
    text.parse::<JobId>().map(JobId::get).map_err(|_| {
        ApiFail::new(
            ErrorDetail::InvalidRequest {
                field: Some("job".into()),
            },
            format!("`{text}` is not a job id"),
        )
    })
}

/// Any other `/api/` path.
pub(crate) async fn not_found(uri: Uri) -> ApiFail {
    ApiFail::new(
        ErrorDetail::NotFound {
            entity: "route".into(),
            id: uri.path().to_owned(),
        },
        "no such route",
    )
}

/// The query of `GET /api/v1/health`.
#[derive(Debug, serde::Deserialize)]
struct HealthQuery {
    challenge: Option<String>,
}

/// `GET /api/v1/health`, which needs no credential. With `?challenge=<64 hex>` the answer
/// also carries the hub's proof that it holds this data directory's API token (api §2):
/// clients check it before they send the token.
pub(crate) async fn health(State(core): State<Arc<Core>>, uri: Uri) -> ApiResult<Response> {
    let query: HealthQuery = parse_query(&uri)?;
    let Some(challenge) = query.challenge else {
        return Ok(Json(serde_json::json!({ "status": "ok" })).into_response());
    };
    let invalid = || {
        ApiFail::new(
            ErrorDetail::InvalidRequest {
                field: Some(HEALTH_CHALLENGE_PARAM.into()),
            },
            "`challenge` must be 64 lowercase hexadecimal characters",
        )
    };
    let challenge: HubChallenge = challenge.parse().map_err(|_| invalid())?;
    let proof = hub_proof(&core.api_token, &challenge)
        .map_err(|e| Fail::Other(format!("cannot compute the hub's proof: {e}")))?;
    Ok(Json(serde_json::json!({ "status": "ok", "proof": proof })).into_response())
}

/// `GET /api/v1/agents`.
pub(crate) async fn agents(State(core): State<Arc<Core>>) -> ApiResult<Response> {
    Ok(Json(views::agents(&core)?).into_response())
}

/// `GET /api/v1/nodes`.
pub(crate) async fn nodes(State(core): State<Arc<Core>>) -> ApiResult<Response> {
    let list = core.read(|conn| views::nodes(&core, conn))?;
    Ok(Json(list).into_response())
}

/// Refuses callers other than the API token's holder.
fn token_only(caller: Option<Extension<Caller>>, what: &str) -> ApiResult<()> {
    if caller.map(|Extension(c)| c) == Some(Caller::Token) {
        return Ok(());
    }
    Err(ApiFail::new(
        ErrorDetail::Forbidden,
        format!("only the API token may {what}"),
    ))
}

/// `POST /api/v1/nodes`: registers a node; the answer holds its token.
pub(crate) async fn add_node(
    State(core): State<Arc<Core>>,
    caller: Option<Extension<Caller>>,
    body: Bytes,
) -> ApiResult<Response> {
    token_only(caller, "manage nodes")?;
    let request: AddNodeRequest = parse_body(&body)?;
    let added = nodes::add(&core, &request.name)?;
    Ok((
        StatusCode::CREATED,
        [(header::CACHE_CONTROL, "no-store")],
        Json(added),
    )
        .into_response())
}

/// Checks a request that names a node in its path: the caller, and an empty body.
fn node_action(caller: Option<Extension<Caller>>, body: &Bytes) -> ApiResult<()> {
    token_only(caller, "manage nodes")?;
    if !body.iter().all(u8::is_ascii_whitespace) {
        let NodeActionRequest {} = parse_body(body)?;
    }
    Ok(())
}

/// `POST /api/v1/nodes/{name}/drain`.
pub(crate) async fn drain_node(
    State(core): State<Arc<Core>>,
    caller: Option<Extension<Caller>>,
    Path(name): Path<String>,
    body: Bytes,
) -> ApiResult<Response> {
    node_action(caller, &body)?;
    Ok(Json(nodes::set_draining(&core, &name, true)?).into_response())
}

/// `POST /api/v1/nodes/{name}/resume`.
pub(crate) async fn resume_node(
    State(core): State<Arc<Core>>,
    caller: Option<Extension<Caller>>,
    Path(name): Path<String>,
    body: Bytes,
) -> ApiResult<Response> {
    node_action(caller, &body)?;
    Ok(Json(nodes::set_draining(&core, &name, false)?).into_response())
}

/// `POST /api/v1/nodes/{name}/forget`.
pub(crate) async fn forget_node(
    State(core): State<Arc<Core>>,
    caller: Option<Extension<Caller>>,
    Path(name): Path<String>,
    body: Bytes,
) -> ApiResult<Response> {
    node_action(caller, &body)?;
    Ok(Json(nodes::forget(&core, &name)?).into_response())
}

/// `GET /api/v1/jobs`.
pub(crate) async fn list_jobs(State(core): State<Arc<Core>>, uri: Uri) -> ApiResult<Response> {
    let query: ListJobsQuery = parse_query(&uri)?;
    let limit = page(query.limit, DEFAULT_PAGE, MAX_PAGE)?;
    let task = query.task.map(|t| t.into_inner());
    let state = query.state.map(|s| enum_str(&s));
    let before = query.before.map_or(i64::MAX, |b| i64_of(b.get()));
    let fetch = i64::from(limit) + 1;
    let mut jobs = core.read(|conn| {
        views::jobs_where(
            &core,
            conn,
            "WHERE (?1 IS NULL OR j.task = ?1) AND (?2 IS NULL OR j.state = ?2) AND j.id < ?3
             ORDER BY j.id DESC LIMIT ?4",
            &[&task, &state, &before, &fetch],
        )
    })?;
    let more = jobs.len() > limit as usize;
    jobs.truncate(limit as usize);
    let next_before = if more {
        jobs.last().map(|j| j.id)
    } else {
        None
    };
    Ok(Json(JobList { jobs, next_before }).into_response())
}

/// `POST /api/v1/jobs`.
pub(crate) async fn dispatch(
    State(core): State<Arc<Core>>,
    caller: Option<Extension<Caller>>,
    body: Bytes,
) -> ApiResult<Response> {
    token_only(caller, "dispatch")?;
    let request: DispatchRequest = parse_body(&body)?;
    Ok(dispatched(jobs::dispatch(&core, request)?))
}

/// `POST /api/v1/commands`.
pub(crate) async fn run(
    State(core): State<Arc<Core>>,
    caller: Option<Extension<Caller>>,
    body: Bytes,
) -> ApiResult<Response> {
    token_only(caller, "run commands")?;
    let request: RunRequest = parse_body(&body)?;
    Ok(dispatched(jobs::run(&core, &request)?))
}

fn dispatched(dispatched: jobs::Dispatched) -> Response {
    let status = if dispatched.created {
        StatusCode::CREATED
    } else {
        StatusCode::OK
    };
    (status, Json(dispatched.response)).into_response()
}

/// `GET /api/v1/jobs/{job}`.
pub(crate) async fn job(
    State(core): State<Arc<Core>>,
    Path(id): Path<String>,
) -> ApiResult<Response> {
    let id = job_id(&id)?;
    let view = core
        .read(|conn| views::job(&core, conn, id))?
        .ok_or_else(|| Fail::not_found("job", id))?;
    Ok(Json(view).into_response())
}

/// `GET /api/v1/jobs/{job}/steps`.
pub(crate) async fn steps(
    State(core): State<Arc<Core>>,
    Path(id): Path<String>,
    uri: Uri,
) -> ApiResult<Response> {
    let id = job_id(&id)?;
    let query: StepsQuery = parse_query(&uri)?;
    let limit = page(query.limit, DEFAULT_STEPS, MAX_STEPS)?;
    let kinds: Vec<String> = query
        .kinds
        .map(|k| k.0.iter().map(|kind| kind.as_str().to_owned()).collect())
        .unwrap_or_default();
    let list = core.read(|conn| {
        let job = crate::store::job(conn, id)?.ok_or_else(|| Fail::not_found("job", id))?;
        let attempt = query.attempt.map_or(job.attempts, |a| a.get());
        if attempt == 0 {
            return Ok(StepList {
                steps: Vec::new(),
                next_after_seq: None,
            });
        }
        let (steps, more) = views::step_rows(
            conn,
            id,
            attempt,
            query.after_seq,
            query.tail,
            &kinds,
            limit,
        )?;
        let next_after_seq = if more {
            steps.last().map(|s| s.seq)
        } else {
            None
        };
        Ok(StepList {
            steps,
            next_after_seq,
        })
    })?;
    Ok(Json(list).into_response())
}

/// `GET /api/v1/jobs/{job}/report`.
pub(crate) async fn job_report(
    State(core): State<Arc<Core>>,
    Path(id): Path<String>,
) -> ApiResult<Response> {
    let id = job_id(&id)?;
    let report = core.read(|conn| reports::job_report(conn, id, now_ms()))?;
    Ok(Json(report).into_response())
}

/// `GET /api/v1/tasks/{task}/report`.
pub(crate) async fn task_report(
    State(core): State<Arc<Core>>,
    Path(id): Path<String>,
) -> ApiResult<Response> {
    let report = core.read(|conn| reports::task_report(conn, &id, now_ms()))?;
    Ok(Json(report).into_response())
}

/// `POST /api/v1/jobs/{job}/checks/{check}/review`.
pub(crate) async fn review_check(
    State(core): State<Arc<Core>>,
    caller: Option<Extension<Caller>>,
    Path((id, check)): Path<(String, String)>,
    body: Bytes,
) -> ApiResult<Response> {
    token_only(caller, "change a result")?;
    let id = job_id(&id)?;
    let request: ReviewCheckRequest = parse_body(&body)?;
    Ok(Json(reports::review(&core, id, &check, &request)?).into_response())
}

/// How long `POST .../messages` waits for what became of the message.
const MESSAGE_WAIT: Duration = Duration::from_secs(20);

/// `POST /api/v1/jobs/{job}/messages`.
pub(crate) async fn send_message(
    State(core): State<Arc<Core>>,
    caller: Option<Extension<Caller>>,
    Path(id): Path<String>,
    body: Bytes,
) -> ApiResult<Response> {
    token_only(caller, "send messages to agents")?;
    let id = job_id(&id)?;
    let request: SendMessageRequest = parse_body(&body)?;
    let mut message = crate::messages::send(&core, id, &request)?;
    let deadline = tokio::time::Instant::now() + MESSAGE_WAIT;
    while !message.state.is_final()
        && tokio::time::Instant::now() < deadline
        && !core.shutting_down()
    {
        tokio::time::sleep(Duration::from_millis(100)).await;
        message = core.read(|conn| crate::messages::message(conn, &message.id))?;
    }
    Ok(Json(message).into_response())
}

/// `POST /api/v1/jobs/{job}/continue`.
pub(crate) async fn continue_job(
    State(core): State<Arc<Core>>,
    caller: Option<Extension<Caller>>,
    Path(id): Path<String>,
    body: Bytes,
) -> ApiResult<Response> {
    token_only(caller, "continue jobs")?;
    let id = job_id(&id)?;
    let request: ContinueRequest = parse_body(&body)?;
    let created = jobs::continue_job(&core, id, &request)?;
    Ok(dispatched(created))
}

/// `GET /api/v1/files/{sha256}`: with the board's cookie only files shown as evidence, with
/// the API token any file of an attempt.
pub(crate) async fn file(
    State(core): State<Arc<Core>>,
    caller: Option<Extension<Caller>>,
    Path(sha): Path<String>,
    headers: HeaderMap,
) -> ApiResult<Response> {
    let evidence_only = caller.map(|Extension(c)| c) != Some(Caller::Token);
    let Ok(digest) = sha.parse::<Sha256Digest>() else {
        return Err(reports::no_file(&sha).into());
    };
    if !core.read(|conn| reports::may_fetch(conn, &digest, evidence_only))? {
        return Err(reports::no_file(&sha).into());
    }
    let mut response = blobs::serve(&core, digest, &headers).await;
    if response.status().is_success() {
        reports::guard_file(&mut response, &blobs::blob_path(&core.data_dir, &digest));
    }
    Ok(response)
}

/// Reads the digest in the path of an upload.
fn upload_digest(caller: Option<Extension<Caller>>, sha: &str) -> ApiResult<Sha256Digest> {
    token_only(caller, "send files")?;
    sha.parse().map_err(|_| {
        ApiFail::new(
            ErrorDetail::InvalidRequest {
                field: Some("sha256".into()),
            },
            "not a SHA-256 digest",
        )
    })
}

fn upload_answer(status: &BlobStatus) -> Response {
    Json(UploadStatus {
        complete: status.state == BlobState::Complete,
        received: status.received,
    })
    .into_response()
}

/// `GET /api/v1/uploads/{sha256}`: how much of a file for a dispatch the hub has.
pub(crate) async fn upload_status(
    State(core): State<Arc<Core>>,
    caller: Option<Extension<Caller>>,
    Path(sha): Path<String>,
) -> ApiResult<Response> {
    let sha = upload_digest(caller, &sha)?;
    Ok(upload_answer(&blobs::client_status(&core, &sha)?))
}

/// `PUT /api/v1/uploads/{sha256}?offset=N&size=S`: the next chunk of it.
pub(crate) async fn upload(
    State(core): State<Arc<Core>>,
    caller: Option<Extension<Caller>>,
    Path(sha): Path<String>,
    uri: Uri,
    body: Body,
) -> ApiResult<Response> {
    let sha = upload_digest(caller, &sha)?;
    let query: UploadQuery = parse_query(&uri)?;
    let sender = blobs::Sender::Client;
    let status = blobs::receive(&core, sender, &sha, query.offset, query.size, body)
        .await
        .map_err(files::upload_error)?;
    Ok(upload_answer(&status))
}

fn stop_body(body: &Bytes) -> ApiResult<StopRequest> {
    if body.iter().all(u8::is_ascii_whitespace) {
        Ok(StopRequest::default())
    } else {
        parse_body(body)
    }
}

/// `POST /api/v1/jobs/{job}/stop`.
pub(crate) async fn stop(
    State(core): State<Arc<Core>>,
    caller: Option<Extension<Caller>>,
    Path(id): Path<String>,
    body: Bytes,
) -> ApiResult<Response> {
    let id = job_id(&id)?;
    let request = stop_body(&body)?;
    let board = caller.map(|Extension(c)| c) == Some(Caller::Board);
    Ok(Json(jobs::stop(&core, id, &request, board)?).into_response())
}

/// `POST /api/v1/jobs/{job}/cancel`.
pub(crate) async fn cancel(
    State(core): State<Arc<Core>>,
    caller: Option<Extension<Caller>>,
    Path(id): Path<String>,
    body: Bytes,
) -> ApiResult<Response> {
    let id = job_id(&id)?;
    let request = stop_body(&body)?;
    let board = caller.map(|Extension(c)| c) == Some(Caller::Board);
    Ok(Json(jobs::cancel(&core, id, &request, board)?).into_response())
}

/// `GET /api/v1/tasks`.
pub(crate) async fn list_tasks(State(core): State<Arc<Core>>, uri: Uri) -> ApiResult<Response> {
    let query: ListTasksQuery = parse_query(&uri)?;
    let limit = page(query.limit, DEFAULT_PAGE, MAX_PAGE)?;
    let before = match &query.before {
        None => None,
        Some(cursor) => {
            let parsed = cursor
                .split_once(':')
                .and_then(|(ms, id)| ms.parse::<i64>().ok().map(|ms| (ms, id.to_owned())));
            Some(parsed.ok_or_else(|| {
                ApiFail::new(
                    ErrorDetail::InvalidRequest {
                        field: Some("before".into()),
                    },
                    "`before` is not a cursor from a previous page",
                )
            })?)
        }
    };
    let session = query.session.map(|s| s.into_inner());
    let (tasks, next_before) =
        core.read(|conn| views::tasks_page(conn, session.as_deref(), before, limit))?;
    Ok(Json(TaskList { tasks, next_before }).into_response())
}

/// `GET /api/v1/tasks/{task}`.
pub(crate) async fn task(
    State(core): State<Arc<Core>>,
    Path(id): Path<String>,
) -> ApiResult<Response> {
    let view = core
        .read(|conn| views::task(conn, &id))?
        .ok_or_else(|| Fail::not_found("task", &id))?;
    Ok(Json(view).into_response())
}

/// `GET /api/v1/board`.
pub(crate) async fn board(State(core): State<Arc<Core>>) -> ApiResult<Response> {
    let snapshot = core.read(|conn| views::board(&core, conn))?;
    Ok(Json(snapshot).into_response())
}

/// `POST /api/v1/wait`: long-poll until any or all of the jobs finished or one needs attention, at most 280 s.
pub(crate) async fn wait(
    State(core): State<Arc<Core>>,
    caller: Option<Extension<Caller>>,
    body: Bytes,
) -> ApiResult<Response> {
    token_only(caller, "wait")?;
    let request: WaitRequest = parse_body(&body)?;
    request.validate().map_err(|e| {
        let field = match e {
            WaitRequestError::Target => "jobs",
            WaitRequestError::Timeout => "timeoutS",
        };
        ApiFail::new(
            ErrorDetail::InvalidRequest {
                field: Some(field.into()),
            },
            e.to_string(),
        )
    })?;
    let ids: Vec<u64> = core.read(|conn| {
        if let Some(task) = &request.task {
            if crate::views::task(conn, task.as_str())?.is_none() {
                return Err(Fail::not_found("task", task));
            }
            let mut stmt = conn.prepare(
                "SELECT id FROM jobs WHERE task = ?1 AND state <> 'finished' ORDER BY id",
            )?;
            let ids = stmt
                .query_map([task.as_str()], |r| r.get::<_, i64>(0))?
                .collect::<Result<Vec<_>, _>>()?;
            Ok(ids.into_iter().map(crate::util::u64_of).collect())
        } else {
            let mut seen = HashSet::new();
            let mut ids = Vec::new();
            for id in &request.jobs {
                if crate::store::job(conn, id.get())?.is_none() {
                    return Err(Fail::not_found("job", id.get()));
                }
                if seen.insert(id.get()) {
                    ids.push(id.get());
                }
            }
            Ok(ids)
        }
    })?;
    if ids.is_empty() {
        return Ok(Json(WaitResponse {
            finished: Vec::new(),
            pending: Vec::new(),
            timed_out: false,
            retry_after_s: None,
            attention: Vec::new(),
            attention_cursor: request.attention.unwrap_or(0),
        })
        .into_response());
    }
    let deadline = tokio::time::Instant::now() + Duration::from_secs(u64::from(request.timeout_s));
    let mut finished_rx = core.finished_rx();
    let shutdown = core.shutdown_rx();
    loop {
        finished_rx.borrow_and_update();
        let (finished, pending, attention) = core.read(|conn| {
            let mut finished = Vec::new();
            let mut pending = Vec::new();
            for id in &ids {
                match crate::views::job(&core, conn, *id)? {
                    Some(view) if view.state == JobState::Finished => finished.push(view),
                    _ => pending.push(JobId::new(*id)),
                }
            }
            let attention = match request.attention {
                Some(cursor) => crate::messages::attention(&core, conn, &pending, cursor)?,
                None => (Vec::new(), 0, false),
            };
            Ok((finished, pending, attention))
        })?;
        let (attention, attention_cursor, needed) = attention;
        let done = match request.mode {
            WaitMode::Any => !finished.is_empty(),
            WaitMode::All => pending.is_empty(),
        } || needed;
        let timed_out = tokio::time::Instant::now() >= deadline;
        if done || timed_out || core.shutting_down() {
            let retry_after_s = (!pending.is_empty()).then_some(1);
            return Ok(Json(WaitResponse {
                finished,
                pending,
                timed_out: timed_out && !done,
                retry_after_s,
                attention,
                attention_cursor,
            })
            .into_response());
        }
        tokio::select! {
            _ = finished_rx.changed() => {}
            () = tokio::time::sleep_until(deadline) => {}
            () = wait_shutdown(shutdown.clone()) => {}
        }
    }
}
