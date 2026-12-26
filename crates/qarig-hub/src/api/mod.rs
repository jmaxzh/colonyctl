//! The HTTP API, the board's event stream and the board itself on the API port
//! (`docs/api.md`). Every request passes the `Host` allow-list and the `Origin` check;
//! `/api/` routes other than health need the bearer token or the board's cookie, which
//! only authorises reading, the event stream, and stop and cancel.

mod board;
mod routes;
mod sse;

pub(crate) use board::new_login_code;

use std::sync::Arc;

use axum::Router;
use axum::extract::{Request, State};
use axum::http::{HeaderMap, Method, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use qarig_protocol::api::{ApiError, BOARD_COOKIE_NAME, ErrorDetail, routes as paths};

use crate::core::{Core, Fail};
use crate::util::ct_eq;

/// How a request was authenticated.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Caller {
    /// The API token.
    Token,
    /// The board's cookie.
    Board,
}

/// An API error response.
#[derive(Debug)]
pub(crate) struct ApiFail(pub ApiError);

impl IntoResponse for ApiFail {
    fn into_response(self) -> Response {
        let status =
            StatusCode::from_u16(self.0.http_status()).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        (status, axum::Json(self.0)).into_response()
    }
}

impl From<Fail> for ApiFail {
    fn from(fail: Fail) -> Self {
        match fail {
            Fail::Api(error) => Self(*error),
            other => {
                tracing::warn!(error = %other, "request failed");
                Self(ApiError::new(ErrorDetail::Internal, other.to_string()))
            }
        }
    }
}

impl ApiFail {
    pub(crate) fn new(detail: ErrorDetail, message: impl Into<String>) -> Self {
        Self(ApiError::new(detail, message))
    }
}

/// The router of the API port.
pub(crate) fn router(core: Arc<Core>) -> Router {
    Router::new()
        .route(paths::HEALTH, get(routes::health))
        .route(paths::AGENTS, get(routes::agents))
        .route(paths::NODES, get(routes::nodes).post(routes::add_node))
        .route(paths::NODE_DRAIN, post(routes::drain_node))
        .route(paths::NODE_RESUME, post(routes::resume_node))
        .route(paths::NODE_FORGET, post(routes::forget_node))
        .route(paths::JOBS, get(routes::list_jobs).post(routes::dispatch))
        .route(paths::COMMANDS, post(routes::run))
        .route(paths::JOB, get(routes::job))
        .route(paths::JOB_STEPS, get(routes::steps))
        .route(paths::JOB_REPORT, get(routes::job_report))
        .route(paths::CHECK_REVIEW, post(routes::review_check))
        .route(paths::JOB_MESSAGES, post(routes::send_message))
        .route(paths::JOB_CONTINUE, post(routes::continue_job))
        .route(paths::FILE, get(routes::file))
        .route(
            paths::UPLOAD,
            get(routes::upload_status).put(routes::upload),
        )
        .route(paths::JOB_STOP, post(routes::stop))
        .route(paths::JOB_CANCEL, post(routes::cancel))
        .route(paths::TASKS, get(routes::list_tasks))
        .route(paths::TASK, get(routes::task))
        .route(paths::TASK_REPORT, get(routes::task_report))
        .route(paths::WAIT, post(routes::wait))
        .route(paths::BOARD, get(routes::board))
        .route(paths::EVENTS, get(sse::events))
        .route(paths::BOARD_LOGIN, get(board::login))
        .route(paths::BOARD_LOGIN_LINKS, post(board::login_link))
        .route("/api/{*rest}", axum::routing::any(routes::not_found))
        .fallback(board::asset)
        .layer(axum::extract::DefaultBodyLimit::max(MAX_BODY_BYTES))
        .layer(middleware::map_response(error_bodies))
        .layer(middleware::from_fn_with_state(Arc::clone(&core), guard))
        .with_state(core)
}

/// The largest request body the API reads.
const MAX_BODY_BYTES: usize = 4 * 1024 * 1024;

/// Gives the errors axum produces itself (a body over the limit, a method a route does
/// not have) an `ApiError` body like every other error (api §4).
async fn error_bodies(response: Response) -> Response {
    let status = response.status();
    let json = response
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.starts_with("application/json"));
    let fail = match status {
        _ if json => return response,
        StatusCode::PAYLOAD_TOO_LARGE => ApiFail::new(
            ErrorDetail::PayloadTooLarge {
                limit: MAX_BODY_BYTES as u64,
            },
            format!("the request body exceeds {MAX_BODY_BYTES} bytes"),
        ),
        StatusCode::METHOD_NOT_ALLOWED => ApiFail::new(
            ErrorDetail::InvalidRequest { field: None },
            "this route does not take this method",
        ),
        _ => return response,
    };
    let mut rewritten = fail.into_response();
    *rewritten.status_mut() = status;
    rewritten
}

fn forbidden(message: &str) -> Response {
    ApiFail::new(ErrorDetail::Forbidden, message).into_response()
}

fn unauthorized(message: &str) -> Response {
    ApiFail::new(ErrorDetail::Unauthorized, message).into_response()
}

/// The `Host` values the API answers to (against DNS rebinding).
fn host_allowed(core: &Core, headers: &HeaderMap) -> bool {
    let port = core.api_addr.port();
    headers
        .get(header::HOST)
        .and_then(|h| h.to_str().ok())
        .is_some_and(|host| {
            host == format!("127.0.0.1:{port}") || host == format!("localhost:{port}")
        })
}

/// Whether the `Origin` header, if any, is the API's own.
fn origin_allowed(core: &Core, origin: &str) -> bool {
    let port = core.api_addr.port();
    origin == format!("http://127.0.0.1:{port}") || origin == format!("http://localhost:{port}")
}

/// The value of the board cookie, if the request carries one.
pub(crate) fn board_cookie(headers: &HeaderMap) -> Option<String> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .filter_map(|pair| pair.trim().split_once('='))
        .find(|(name, _)| *name == BOARD_COOKIE_NAME)
        .map(|(_, value)| value.to_owned())
}

/// Whether a board-cookie request may use this route: reads, the event stream, and
/// stop and cancel.
fn board_may(method: &Method, path: &str) -> bool {
    if method == Method::GET {
        return true;
    }
    method == Method::POST
        && path.starts_with("/api/v1/jobs/")
        && (path.ends_with("/stop") || path.ends_with("/cancel"))
}

async fn guard(State(core): State<Arc<Core>>, mut request: Request, next: Next) -> Response {
    if !host_allowed(&core, request.headers()) {
        return forbidden("the Host header is not allowed");
    }
    let origin = request
        .headers()
        .get(header::ORIGIN)
        .map(|o| o.to_str().unwrap_or("").to_owned());
    if let Some(origin) = &origin
        && !origin_allowed(&core, origin)
    {
        return forbidden("the Origin header is not allowed");
    }
    let path = request.uri().path().to_owned();
    if path.starts_with("/api/") && path != paths::HEALTH {
        let bearer = request
            .headers()
            .get(header::AUTHORIZATION)
            .map(|v| v.to_str().unwrap_or("").to_owned());
        let caller = if let Some(value) = bearer {
            let token = value.strip_prefix("Bearer ").unwrap_or("").trim();
            if !ct_eq(token.as_bytes(), core.api_token.as_bytes()) {
                return unauthorized("invalid API token");
            }
            Caller::Token
        } else if let Some(cookie) = board_cookie(request.headers()) {
            let now = crate::util::now_ms();
            let known = core
                .sessions
                .lock()
                .map(|s| {
                    s.iter().any(|(v, expires)| {
                        *expires > now && ct_eq(v.as_bytes(), cookie.as_bytes())
                    })
                })
                .unwrap_or(false);
            if !known {
                return unauthorized("the board session is not valid; open a new login link");
            }
            if !board_may(request.method(), &path) {
                return forbidden("the board cookie does not authorise this request");
            }
            if request.method() != Method::GET && origin.is_none() {
                return forbidden(
                    "requests that change state with the board cookie must carry Origin",
                );
            }
            Caller::Board
        } else {
            return unauthorized("missing API token");
        };
        request.extensions_mut().insert(caller);
    }
    next.run(request).await
}
