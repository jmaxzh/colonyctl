//! The board: the one-time login link exchanged for the session cookie, and the board's
//! static files, embedded from `web/dist` at build time and served with the CSP of
//! architecture §10. A build without `web/dist` serves a page saying so.

use std::sync::Arc;

use axum::Extension;
use axum::extract::{Query, State};
use axum::http::{HeaderValue, StatusCode, Uri, header};
use axum::response::{Html, IntoResponse, Response};
use colonyctl_protocol::api::{BOARD_COOKIE_NAME, BoardLoginLink, ErrorDetail, routes as paths};
use rust_embed::RustEmbed;
use serde::Deserialize;

use super::{ApiFail, Caller};
use crate::core::Core;
use crate::util::{ct_eq, now_ms, random_hex32};

/// The board's Content Security Policy (architecture §10).
/// `frame-ancestors 'none'` keeps other pages, including pages of other servers on
/// `127.0.0.1`, from framing the board with its cookie.
pub(crate) const CSP: &str =
    "default-src 'self'; img-src 'self' data:; connect-src 'self'; frame-ancestors 'none'";

/// How long a board session lasts, in milliseconds; then a new login link is needed.
pub(crate) const SESSION_TTL_MS: i64 = 24 * 60 * 60 * 1000;

/// How long a login code stays valid, in milliseconds.
pub(crate) const LOGIN_CODE_TTL_MS: i64 = 10 * 60 * 1000;

#[derive(RustEmbed)]
#[folder = "../../web/dist"]
#[allow_missing = true]
struct Assets;

const PLACEHOLDER: &str = "<!doctype html>
<html lang=\"en\"><head><meta charset=\"utf-8\"><title>colonyctl</title></head>
<body>
<h1>colonyctl</h1>
<p>The board was not built into this colonyctl binary. Run <code>pnpm install</code> and
<code>pnpm build</code> in <code>web/</code>, then build colonyctl again.</p>
<p>The API is available at <code>/api/v1/</code>.</p>
</body></html>
";

/// Creates a one-time login code and returns it.
pub(crate) fn new_login_code(core: &Core) -> String {
    let code = random_hex32();
    if let Ok(mut logins) = core.logins.lock() {
        let now = now_ms();
        logins.retain(|_, expires| *expires > now);
        logins.insert(code.clone(), now + LOGIN_CODE_TTL_MS);
    }
    code
}

#[derive(Debug, Deserialize)]
pub(crate) struct LoginQuery {
    #[serde(default)]
    code: Option<String>,
}

/// `GET /board/login?code=`: exchanges a one-time code for a session cookie and
/// redirects to `/`.
pub(crate) async fn login(
    State(core): State<Arc<Core>>,
    Query(query): Query<LoginQuery>,
) -> Response {
    let now = now_ms();
    let valid = query.code.as_deref().is_some_and(|code| {
        core.logins.lock().is_ok_and(|mut logins| {
            let found = logins
                .iter()
                .find(|(known, expires)| {
                    ct_eq(known.as_bytes(), code.as_bytes()) && **expires > now
                })
                .map(|(known, _)| known.clone());
            found.is_some_and(|known| logins.remove(&known).is_some())
        })
    });
    if !valid {
        return login_failed();
    }
    let session = random_hex32();
    if let Ok(mut sessions) = core.sessions.lock() {
        sessions.retain(|_, expires| *expires > now);
        sessions.insert(session.clone(), now + SESSION_TTL_MS);
    }
    let cookie = format!("{BOARD_COOKIE_NAME}={session}; HttpOnly; SameSite=Strict; Path=/");
    let mut response = (StatusCode::SEE_OTHER, [(header::LOCATION, "/")]).into_response();
    if let Ok(value) = HeaderValue::from_str(&cookie) {
        response.headers_mut().insert(header::SET_COOKIE, value);
    }
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

/// A short page for a login link that is invalid, used or expired, saying how to get a
/// new one.
fn login_failed() -> Response {
    let page = "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\">\
                <title>colonyctl board</title></head><body>\
                <h1>This login link is invalid, used or expired</h1>\
                <p>Run <code>colonyctl board</code> to print a new one-time login link.</p>\
                </body></html>";
    let mut response = (StatusCode::UNAUTHORIZED, Html(page)).into_response();
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

/// `POST /api/v1/board/login-links` (API token only; the board cookie may not mint
/// links): a new one-time login link.
pub(crate) async fn login_link(
    State(core): State<Arc<Core>>,
    caller: Option<Extension<Caller>>,
) -> Response {
    if !matches!(caller.map(|Extension(c)| c), Some(Caller::Token)) {
        return ApiFail::new(ErrorDetail::Forbidden, "login links need the API token")
            .into_response();
    }
    let code = new_login_code(&core);
    axum::Json(BoardLoginLink {
        url: format!("http://{}{}?code={code}", core.api_addr, paths::BOARD_LOGIN),
    })
    .into_response()
}

/// Serves the board's files; unknown paths without an extension get `index.html` so the
/// board's own routes and deep links work.
pub(crate) async fn asset(uri: Uri) -> Response {
    let path = uri.path().trim_start_matches('/');
    let path = if path.is_empty() { "index.html" } else { path };
    let (file, name) = match Assets::get(path) {
        Some(file) => (Some(file), path),
        None if !path.rsplit('/').next().unwrap_or("").contains('.') => {
            (Assets::get("index.html"), "index.html")
        }
        None => (None, path),
    };
    let mut response = match file {
        Some(file) => {
            let mime = mime_guess::from_path(name).first_or_octet_stream();
            let mut response = file.data.into_owned().into_response();
            if let Ok(value) = HeaderValue::from_str(mime.as_ref()) {
                response.headers_mut().insert(header::CONTENT_TYPE, value);
            }
            response
        }
        None if name == "index.html" => {
            let mut response = PLACEHOLDER.into_response();
            response.headers_mut().insert(
                header::CONTENT_TYPE,
                HeaderValue::from_static("text/html; charset=utf-8"),
            );
            response
        }
        None => (StatusCode::NOT_FOUND, "not found").into_response(),
    };
    response.headers_mut().insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(CSP),
    );
    response.headers_mut().insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    response
        .headers_mut()
        .insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    response
}
