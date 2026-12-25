//! The HTTP client of the CLI and the MCP server: the API on `127.0.0.1` with the token
//! from the data directory (`docs/api.md` §2, §3).
//!
//! Before every request that carries the token the client checks that what answers on the
//! API port is the hub of this data directory ([`ApiClient::health`]): while the hub is
//! down, another program, possibly of another user, can listen on the port, and must not
//! receive the token.
//!
//! Responses are returned as JSON values, exactly as the hub sent them, so `--json` output
//! and MCP results pass on fields this version does not know. Callers that need typed
//! values decode them with [`decode`].

use std::time::Duration;

use qarig_protocol::api::{ApiError, ErrorDetail, HEALTH_CHALLENGE_PARAM, HubChallenge, HubProof};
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

/// How long sending a message to an agent may take: the hub waits up to 20 seconds for it to
/// arrive.
pub const MESSAGE_TIMEOUT: Duration = Duration::from_secs(50);

/// How long the check of the hub before a request may take.
const HEALTH_TIMEOUT: Duration = Duration::from_secs(5);

/// How long fetching a file (at most 256 MiB, over loopback) may take.
const FILE_TIMEOUT: Duration = Duration::from_secs(120);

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
            // The API never redirects these routes. Followed, a redirect would let whatever
            // listens on the API port pass the health check with another hub's proof, and
            // then receive the token itself.
            .redirect(reqwest::redirect::Policy::none())
            .user_agent(concat!("qarig/", env!("CARGO_PKG_VERSION")))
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

    /// `GET` with the token, once the hub proved itself ([`Self::health`]).
    pub async fn get<S: AsRef<str>>(
        &self,
        path: &[S],
        query: &[(String, String)],
    ) -> Result<Value, Failure> {
        self.health().await?;
        let request = self
            .http
            .get(self.url(path, query))
            .bearer_auth(&self.token)
            .timeout(REQUEST_TIMEOUT);
        self.send(request).await
    }

    /// `GET` of a file with the token, once the hub proved itself.
    pub async fn get_bytes<S: AsRef<str>>(&self, path: &[S]) -> Result<Vec<u8>, Failure> {
        self.health().await?;
        let response = self
            .http
            .get(self.url(path, &[]))
            .bearer_auth(&self.token)
            .timeout(FILE_TIMEOUT)
            .send()
            .await
            .map_err(|e| self.transport_error(&e))?;
        let status = response.status();
        let body = response
            .bytes()
            .await
            .map_err(|e| self.transport_error(&e))?;
        if status.is_success() {
            return Ok(Vec::from(body));
        }
        Err(error_from_response(status.as_u16(), &body))
    }

    /// `PUT` of bytes with the token, once the hub proved itself; it may take `timeout`.
    pub async fn put<S: AsRef<str>>(
        &self,
        path: &[S],
        query: &[(String, String)],
        body: Vec<u8>,
        timeout: Duration,
    ) -> Result<Value, Failure> {
        self.health().await?;
        let request = self
            .http
            .put(self.url(path, query))
            .bearer_auth(&self.token)
            .body(body)
            .timeout(timeout);
        self.send(request).await
    }

    /// `POST` of a JSON body with the token, once the hub proved itself
    /// ([`Self::health`]); the request may take `timeout`.
    pub async fn post<S: AsRef<str>, B: Serialize + ?Sized>(
        &self,
        path: &[S],
        body: &B,
        timeout: Duration,
    ) -> Result<Value, Failure> {
        self.health().await?;
        let request = self
            .http
            .post(self.url(path, &[]))
            .bearer_auth(&self.token)
            .json(body)
            .timeout(timeout);
        self.send(request).await
    }

    /// `GET /api/v1/health?challenge=<fresh random challenge>`, which needs no token: checks
    /// in constant time that the answer carries the proof that only a hub holding this data
    /// directory's token can compute (`docs/api.md` §2). [`Self::get`] and [`Self::post`]
    /// call it before every request, so a hub that restarted meanwhile is checked again.
    /// Fails with `hub_unverified` when the proof is missing or wrong, and with
    /// `hub_unreachable` when nothing answers.
    pub async fn health(&self) -> Result<(), Failure> {
        let challenge = HubChallenge::random();
        let query = [(HEALTH_CHALLENGE_PARAM.to_owned(), challenge.to_hex())];
        let request = self
            .http
            .get(self.url(&["api", "v1", "health"], &query))
            .timeout(HEALTH_TIMEOUT);
        let response = request.send().await.map_err(|e| self.transport_error(&e))?;
        let status = response.status();
        let body = response
            .bytes()
            .await
            .map_err(|e| self.transport_error(&e))?;
        let proof = serde_json::from_slice::<Value>(&body)
            .ok()
            .and_then(|v| v.get("proof").and_then(Value::as_str).map(str::to_owned));
        let why = match proof {
            Some(proof) => match proof.parse::<HubProof>() {
                Ok(proof) if proof.verify(&self.token, &challenge) => return Ok(()),
                _ => "its proof does not match the token".to_owned(),
            },
            None if status.is_success() => "it answered without a proof".to_owned(),
            None => format!("it answered HTTP {status} without a proof"),
        };
        Err(Failure::unverified(self.base.as_str(), &why))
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
                "no answer in time: the qarig API at {} ({error}); is `qarig up` running?",
                self.base
            ));
        }
        if error.is_connect() {
            return Failure::unreachable(format!(
                "cannot connect: the qarig API at {} ({error}); is `qarig up` running?",
                self.base
            ));
        }
        // The request reached the API, then the connection went away.
        let mut failure = Failure::unreachable(format!(
            "the connection to the qarig API at {} was lost ({error}); the hub may be restarting",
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
    let (text, _) = qarig_protocol::steps::truncate_text(text.trim(), 200);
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
    use qarig_protocol::node::limits::MAX_PROMPT_BYTES;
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
        Ok(resolved) if resolved.is_dir() => qarig_platform::paths::plain(&resolved)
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

/// A fake HTTP server standing in for whatever listens on the API port, for tests.
#[cfg(test)]
pub(crate) mod fake {
    use std::sync::{Arc, Mutex};

    use qarig_protocol::api::{HubChallenge, hub_proof};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};
    use url::Url;

    /// A token of the right form.
    pub(crate) const TOKEN: &str =
        "5f0e2d4c6b8a19375f0e2d4c6b8a19375f0e2d4c6b8a19375f0e2d4c6b8a1937";

    /// The server's address and every request it received (request line and headers,
    /// lowercased, then the body).
    pub(crate) struct FakeApi {
        pub url: Url,
        pub received: Arc<Mutex<Vec<String>>>,
    }

    impl FakeApi {
        /// The requests received so far.
        pub(crate) fn requests(&self) -> Vec<String> {
            self.received.lock().map(|r| r.clone()).unwrap_or_default()
        }
    }

    /// Starts a server that reads one request per connection and answers with
    /// `respond(request, how many requests came before it)`: `None` drops the connection
    /// without an answer.
    pub(crate) async fn start(
        respond: impl Fn(&str, usize) -> Option<String> + Send + Sync + 'static,
    ) -> FakeApi {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .unwrap_or_else(|e| panic!("{e}"));
        let addr = listener.local_addr().unwrap_or_else(|e| panic!("{e}"));
        let received = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&received);
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let request = read_request(&mut stream).await;
                let index = log
                    .lock()
                    .map(|mut r: std::sync::MutexGuard<'_, Vec<String>>| {
                        r.push(request.clone());
                        r.len() - 1
                    })
                    .unwrap_or(0);
                if let Some(response) = respond(&request, index) {
                    let _ = stream.write_all(response.as_bytes()).await;
                }
            }
        });
        FakeApi {
            url: Url::parse(&format!("http://{addr}")).unwrap_or_else(|e| panic!("{e}")),
            received,
        }
    }

    /// An HTTP response with a JSON body; the connection closes after it.
    pub(crate) fn json(status: u16, body: &str) -> String {
        format!(
            "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        )
    }

    /// The health answer a hub holding `token` gives to the challenge in `request`.
    pub(crate) fn health_with_proof(request: &str, token: &str) -> String {
        let challenge: HubChallenge = request
            .split("challenge=")
            .nth(1)
            .and_then(|rest| rest.get(..64))
            .and_then(|hex| hex.parse().ok())
            .unwrap_or_else(|| panic!("no challenge in {request}"));
        let proof = hub_proof(token, &challenge).unwrap_or_else(|e| panic!("{e}"));
        json(
            200,
            &format!(r#"{{"status":"ok","proof":"{}"}}"#, proof.to_hex()),
        )
    }

    /// Whether a recorded request carried an `Authorization` header.
    pub(crate) fn has_authorization(request: &str) -> bool {
        request.lines().any(|l| l.starts_with("authorization:"))
    }

    /// Reads one HTTP request (headers and a body of `Content-Length` bytes); returns the
    /// request line and headers lowercased, then the body.
    async fn read_request(stream: &mut TcpStream) -> String {
        let mut data = Vec::new();
        let mut buf = [0u8; 4096];
        while let Ok(n) = stream.read(&mut buf).await {
            if n == 0 {
                break;
            }
            data.extend_from_slice(&buf[..n]);
            let text = String::from_utf8_lossy(&data);
            if let Some(end) = text.find("\r\n\r\n") {
                let head = text[..end].to_ascii_lowercase();
                let length = head
                    .lines()
                    .find_map(|l| {
                        l.strip_prefix("content-length:")
                            .and_then(|v| v.trim().parse::<usize>().ok())
                    })
                    .unwrap_or(0);
                if data.len() >= end + 4 + length {
                    return format!("{head}\r\n\r\n{}", &text[end + 4..]);
                }
            }
        }
        String::from_utf8_lossy(&data).to_ascii_lowercase()
    }
}

#[cfg(test)]
mod tests {
    use qarig_protocol::api::{ListJobsQuery, StepKindList, StepsQuery};
    use qarig_protocol::domain::JobState;
    use qarig_protocol::ids::{JobId, TaskId};
    use qarig_protocol::steps::StepKind;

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
        let expected = qarig_platform::paths::plain(&resolved)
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

    /// Something on the API port that cannot prove it is the hub (an older hub without a
    /// proof, another program with a wrong one, an error page): the token is never sent.
    #[tokio::test]
    async fn the_token_is_not_sent_without_the_hub_proof() {
        let other_token = "11".repeat(32);
        type Answer = Box<dyn Fn(&str) -> String + Send + Sync>;
        let answers: [(&str, Answer); 4] = [
            (
                "no proof",
                Box::new(|_| fake::json(200, r#"{"status":"ok"}"#)),
            ),
            (
                "wrong proof",
                Box::new(|_| {
                    fake::json(
                        200,
                        &format!(r#"{{"status":"ok","proof":"{}"}}"#, "0".repeat(64)),
                    )
                }),
            ),
            (
                "proof for another token",
                Box::new(move |r| fake::health_with_proof(r, &other_token)),
            ),
            (
                "error page",
                Box::new(|_| fake::json(404, r#"{"nope":true}"#)),
            ),
        ];
        for (case, answer) in answers {
            let api = fake::start(move |request, _| Some(answer(request))).await;
            let client =
                ApiClient::new(api.url.clone(), fake::TOKEN).unwrap_or_else(|e| panic!("{e}"));
            let failure = client
                .get(&["api", "v1", "agents"], &[])
                .await
                .err()
                .unwrap_or_else(|| panic!("{case}: the request succeeded"));
            assert_eq!(failure.code(), "hub_unverified", "{case}: {failure}");
            assert_eq!(failure.exit_code(), 8, "{case}");
            assert!(
                failure.error.message.contains("api-token"),
                "{case}: {failure}"
            );
            let failure = client
                .post(
                    &["api", "v1", "wait"],
                    &serde_json::json!({}),
                    REQUEST_TIMEOUT,
                )
                .await
                .err()
                .unwrap_or_else(|| panic!("{case}: the request succeeded"));
            assert_eq!(failure.code(), "hub_unverified", "{case}: {failure}");
            let requests = api.requests();
            assert_eq!(requests.len(), 2, "{case}: {requests:?}");
            for request in &requests {
                assert!(
                    request.starts_with("get /api/v1/health?challenge="),
                    "{case}: {request}"
                );
                assert!(!fake::has_authorization(request), "{case}: {request}");
                assert!(!request.contains(fake::TOKEN), "{case}: {request}");
            }
            // A fresh challenge every time.
            assert_ne!(requests[0], requests[1], "{case}");
        }
    }

    /// A program on the API port that redirects the health check to a hub holding the same
    /// token (on another port) does not get the token: the client follows no redirect, so
    /// the proof must come from what answers on the API port itself.
    #[tokio::test]
    async fn the_health_check_follows_no_redirect() {
        let hub =
            fake::start(|request, _| Some(fake::health_with_proof(request, fake::TOKEN))).await;
        let target = hub
            .url
            .join("api/v1/health")
            .unwrap_or_else(|e| panic!("{e}"));
        let squatter = fake::start(move |request, _| {
            let query = request
                .lines()
                .next()
                .and_then(|line| line.split_whitespace().nth(1))
                .and_then(|path| path.split_once('?'))
                .map_or(String::new(), |(_, query)| query.to_owned());
            Some(format!(
                "HTTP/1.1 307 Temporary Redirect\r\nlocation: {target}?{query}\r\n\
                 content-length: 0\r\nconnection: close\r\n\r\n"
            ))
        })
        .await;
        let client =
            ApiClient::new(squatter.url.clone(), fake::TOKEN).unwrap_or_else(|e| panic!("{e}"));
        let failure = client
            .get(&["api", "v1", "agents"], &[])
            .await
            .err()
            .unwrap_or_else(|| panic!("the request succeeded"));
        assert_eq!(failure.code(), "hub_unverified", "{failure}");
        assert!(hub.requests().is_empty(), "{:?}", hub.requests());
        let requests = squatter.requests();
        assert_eq!(requests.len(), 1, "{requests:?}");
        assert!(!fake::has_authorization(&requests[0]), "{}", requests[0]);
    }

    /// A hub that proves itself gets the request with the token; the health check before
    /// it carries none.
    #[tokio::test]
    async fn the_token_is_sent_once_the_hub_proved_itself() {
        let api = fake::start(|request, _| {
            Some(if request.starts_with("get /api/v1/health") {
                fake::health_with_proof(request, fake::TOKEN)
            } else {
                fake::json(200, "[]")
            })
        })
        .await;
        let client = ApiClient::new(api.url.clone(), fake::TOKEN).unwrap_or_else(|e| panic!("{e}"));
        let value = client
            .get(&["api", "v1", "agents"], &[])
            .await
            .unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(value, serde_json::json!([]));
        let requests = api.requests();
        assert_eq!(requests.len(), 2, "{requests:?}");
        assert!(!fake::has_authorization(&requests[0]), "{}", requests[0]);
        assert!(
            requests[1].starts_with("get /api/v1/agents"),
            "{}",
            requests[1]
        );
        assert!(
            requests[1].contains(&format!("authorization: bearer {}", fake::TOKEN)),
            "{}",
            requests[1]
        );
    }
}
