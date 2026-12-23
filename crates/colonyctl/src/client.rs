//! The HTTP client of the CLI and the MCP server: the API on `127.0.0.1` with the token
//! from the data directory (`docs/api.md` §2, §3).
//!
//! Responses are returned as JSON values, exactly as the hub sent them, so `--json` output
//! and MCP results pass on fields this version does not know. Callers that need typed
//! values decode them with [`decode`].

use std::time::Duration;

use colonyctl_protocol::api::{ApiError, ErrorDetail};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
use url::Url;

use crate::failure::Failure;

/// How long an ordinary request may take.
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(60);

/// How much longer than its own `timeoutS` a wait request may take before the client
/// gives up on it.
pub const WAIT_MARGIN: Duration = Duration::from_secs(30);

/// A client of the hub's API.
#[derive(Debug, Clone)]
pub struct ApiClient {
    http: reqwest::Client,
    base: Url,
    token: String,
}

impl ApiClient {
    /// A client for the API at `base` (for example `http://127.0.0.1:7600`) with the API
    /// token `token`.
    pub fn new(base: Url, token: impl Into<String>) -> Result<Self, Failure> {
        let http = reqwest::Client::builder()
            // The API is on loopback; a proxy from the environment must not see the token.
            .no_proxy()
            .user_agent(concat!("colonyctl/", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(|e| Failure::internal(format!("cannot create the HTTP client: {e}")))?;
        Ok(Self {
            http,
            base,
            token: token.into(),
        })
    }

    /// The API's base URL.
    pub fn base_url(&self) -> &Url {
        &self.base
    }

    /// The URL of `path` (segments below the base, each percent-encoded) with `query`.
    pub fn url<S: AsRef<str>>(&self, path: &[S], query: &[(String, String)]) -> Url {
        let mut url = self.base.clone();
        if let Ok(mut segments) = url.path_segments_mut() {
            segments
                .pop_if_empty()
                .extend(path.iter().map(AsRef::as_ref));
        }
        if !query.is_empty() {
            url.query_pairs_mut().extend_pairs(query);
        }
        url
    }

    /// `GET` with the token.
    pub async fn get<S: AsRef<str>>(
        &self,
        path: &[S],
        query: &[(String, String)],
    ) -> Result<Value, Failure> {
        let request = self
            .http
            .get(self.url(path, query))
            .bearer_auth(&self.token)
            .timeout(REQUEST_TIMEOUT);
        self.send(request).await
    }

    /// `POST` of a JSON body with the token; the request may take `timeout`.
    pub async fn post<S: AsRef<str>, B: Serialize + ?Sized>(
        &self,
        path: &[S],
        body: &B,
        timeout: Duration,
    ) -> Result<Value, Failure> {
        let request = self
            .http
            .post(self.url(path, &[]))
            .bearer_auth(&self.token)
            .json(body)
            .timeout(timeout);
        self.send(request).await
    }

    /// `GET /api/v1/health`, which needs no token.
    pub async fn health(&self) -> Result<(), Failure> {
        let request = self
            .http
            .get(self.url(&["api", "v1", "health"], &[]))
            .timeout(Duration::from_secs(5));
        let response = request.send().await.map_err(|e| self.transport_error(&e))?;
        if response.status().is_success() {
            Ok(())
        } else {
            Err(Failure::new(
                ErrorDetail::Unavailable,
                format!(
                    "the API answered its health check with {}",
                    response.status()
                ),
            ))
        }
    }

    async fn send(&self, request: reqwest::RequestBuilder) -> Result<Value, Failure> {
        let response = request.send().await.map_err(|e| self.transport_error(&e))?;
        let status = response.status();
        let body = response
            .bytes()
            .await
            .map_err(|e| self.transport_error(&e))?;
        if status.is_success() {
            if body.is_empty() {
                return Ok(Value::Null);
            }
            return serde_json::from_slice(&body).map_err(|e| {
                Failure::internal(format!("the API sent a response that is not JSON: {e}"))
            });
        }
        Err(error_from_response(status.as_u16(), &body))
    }

    fn transport_error(&self, error: &reqwest::Error) -> Failure {
        if error.is_timeout() {
            return Failure::unreachable(format!(
                "no answer in time: the colonyctl API at {} ({error}); is `colonyctl up` running?",
                self.base
            ));
        }
        if error.is_connect() {
            return Failure::unreachable(format!(
                "cannot connect: the colonyctl API at {} ({error}); is `colonyctl up` running?",
                self.base
            ));
        }
        // The request reached the API, then the connection went away.
        let mut failure = Failure::unreachable(format!(
            "the connection to the colonyctl API at {} was lost ({error}); the hub may be restarting",
            self.base
        ));
        failure.connection_lost = true;
        failure
    }
}

/// The failure for an error response: the body if it is an [`ApiError`] (codes this
/// version does not know become `other`, the body is kept), otherwise an error derived
/// from the status.
pub fn error_from_response(status: u16, body: &[u8]) -> Failure {
    if let Ok(raw) = serde_json::from_slice::<Value>(body)
        && let Ok(error) = serde_json::from_value::<ApiError>(raw.clone())
    {
        return Failure {
            error,
            raw: Some(raw),
            connection_lost: false,
        };
    }
    let text = String::from_utf8_lossy(body);
    let (text, _) = colonyctl_protocol::steps::truncate_text(text.trim(), 200);
    let detail = match status {
        400 => ErrorDetail::InvalidRequest { field: None },
        401 => ErrorDetail::Unauthorized,
        403 => ErrorDetail::Forbidden,
        503 => ErrorDetail::Unavailable,
        _ => ErrorDetail::Other,
    };
    Failure::new(detail, format!("HTTP {status}: {text}"))
}

/// Refuses a prompt the hub would refuse, before it is sent: a request body the hub
/// stops reading ends as a broken connection, not as `payload_too_large`.
pub fn check_prompt(prompt: &str) -> Result<(), Failure> {
    use colonyctl_protocol::node::limits::MAX_PROMPT_BYTES;
    if prompt.len() > MAX_PROMPT_BYTES {
        return Err(Failure::new(
            ErrorDetail::PayloadTooLarge {
                limit: MAX_PROMPT_BYTES as u64,
            },
            format!("the prompt exceeds {MAX_PROMPT_BYTES} bytes"),
        ));
    }
    Ok(())
}

/// The form in which to send a workspace directory: for a directory on this machine, its
/// resolved plain form, the form in which nodes report their workspace roots, so that the
/// hub's lexical match holds whatever spelling was given (Windows 8.3 short names such as
/// `C:\Users\RUNNER~1`, symbolic links such as macOS's `/var` for `/private/var`, letter
/// case). A path that is not an existing directory here, for example a directory on
/// another machine, is sent as given.
pub fn local_workspace_form(path: &str) -> String {
    let given = std::path::Path::new(path);
    if !given.is_absolute() {
        return path.to_owned();
    }
    match std::fs::canonicalize(given) {
        Ok(resolved) if resolved.is_dir() => colonyctl_platform::paths::plain(&resolved)
            .to_str()
            .map_or_else(|| path.to_owned(), str::to_owned),
        _ => path.to_owned(),
    }
}

/// Decodes a response into an API type.
pub fn decode<T: DeserializeOwned>(value: Value) -> Result<T, Failure> {
    serde_json::from_value(value)
        .map_err(|e| Failure::internal(format!("unexpected response from the API: {e}")))
}

/// The query string of an API query type: its non-null fields, as their JSON names, with
/// strings unquoted.
pub fn query_pairs<T: Serialize>(query: &T) -> Result<Vec<(String, String)>, Failure> {
    let value = serde_json::to_value(query)
        .map_err(|e| Failure::internal(format!("cannot encode the query: {e}")))?;
    let Value::Object(fields) = value else {
        return Err(Failure::internal("a query must be an object"));
    };
    Ok(fields
        .into_iter()
        .filter_map(|(name, value)| {
            let text = match value {
                Value::Null => return None,
                Value::String(text) => text,
                other => other.to_string(),
            };
            Some((name, text))
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use colonyctl_protocol::api::{ListJobsQuery, StepKindList, StepsQuery};
    use colonyctl_protocol::domain::JobState;
    use colonyctl_protocol::ids::{JobId, TaskId};
    use colonyctl_protocol::steps::StepKind;

    use super::*;

    fn client() -> ApiClient {
        let base = Url::parse("http://127.0.0.1:7600").unwrap_or_else(|e| panic!("{e}"));
        ApiClient::new(base, "t").unwrap_or_else(|e| panic!("{e}"))
    }

    #[test]
    fn urls_encode_segments_and_queries() {
        let query = query_pairs(&ListJobsQuery {
            task: Some(TaskId::new("claude-code:a b")),
            state: Some(JobState::Running),
            limit: Some(5),
            before: Some(JobId::new(9)),
        })
        .unwrap_or_else(|e| panic!("{e}"));
        let url = client().url(&["api", "v1", "jobs"], &query);
        assert_eq!(
            url.as_str(),
            "http://127.0.0.1:7600/api/v1/jobs?before=9&limit=5&state=running&task=claude-code%3Aa+b"
        );
        let url = client().url(&["api", "v1", "tasks", "claude-code:x/y"], &[]);
        assert_eq!(
            url.as_str(),
            "http://127.0.0.1:7600/api/v1/tasks/claude-code:x%2Fy"
        );
        let steps = query_pairs(&StepsQuery {
            tail: Some(3),
            kinds: Some(StepKindList(vec![StepKind::Message, StepKind::Error])),
            ..StepsQuery::default()
        })
        .unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(
            steps,
            vec![
                ("kinds".to_owned(), "message,error".to_owned()),
                ("tail".to_owned(), "3".to_owned())
            ]
        );
    }

    #[test]
    fn error_bodies_are_kept_and_unknown_codes_become_other() {
        let failure = error_from_response(
            404,
            br#"{"code":"not_found","message":"no job #3","entity":"job","id":"3"}"#,
        );
        assert_eq!(failure.exit_code(), 3);
        assert_eq!(failure.code(), "not_found");

        let failure = error_from_response(418, br#"{"code":"teapot","message":"short","x":1}"#);
        assert_eq!(failure.error.detail, ErrorDetail::Other);
        assert_eq!(failure.exit_code(), 1);
        // The body is passed on as the hub sent it.
        assert_eq!(failure.to_json()["code"], "teapot");
        assert_eq!(failure.to_json()["x"], 1);

        let failure = error_from_response(401, b"<html>nope</html>");
        assert_eq!(failure.error.detail, ErrorDetail::Unauthorized);
        assert_eq!(failure.exit_code(), 7);
        let failure = error_from_response(502, b"bad gateway");
        assert_eq!(failure.exit_code(), 1);
    }

    #[test]
    fn local_workspaces_go_out_in_the_form_nodes_report_roots_in() {
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        std::fs::create_dir(dir.path().join("sub")).unwrap_or_else(|e| panic!("{e}"));
        let resolved = std::fs::canonicalize(dir.path()).unwrap_or_else(|e| panic!("{e}"));
        let expected = colonyctl_platform::paths::plain(&resolved)
            .to_string_lossy()
            .into_owned();
        let text = |p: &std::path::Path| p.to_string_lossy().into_owned();
        // The temporary directory as the system names it, which may use 8.3 short names
        // (Windows) or a symbolic link (macOS's /var), and a spelling through `..`.
        assert_eq!(local_workspace_form(&text(dir.path())), expected);
        let roundabout = dir.path().join("sub").join("..");
        assert_eq!(local_workspace_form(&text(&roundabout)), expected);
        // Not a directory here (on another machine, say), or relative: sent as given.
        let elsewhere = text(&dir.path().join("missing"));
        assert_eq!(local_workspace_form(&elsewhere), elsewhere);
        assert_eq!(local_workspace_form("relative/dir"), "relative/dir");
    }
}
