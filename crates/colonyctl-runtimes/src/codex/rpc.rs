//! A JSON-RPC 2.0 client over newline-delimited JSON, the transport of `codex app-server`
//! on stdio.
//!
//! The client is generic over [`AsyncRead`] and [`AsyncWrite`], so tests drive it over
//! in-memory pipes. A background task reads the agent's lines: responses complete the
//! pending request with the same id, notifications and server requests go to the
//! [`Incoming`] channel. When the agent closes its output (it exited, or a configuration
//! error made it exit at once), every pending request fails with
//! [`RuntimeError::SessionEnded`] and the channel closes, so nothing waits forever.
//!
//! Every line in both directions, and every line of the agent's stderr, is appended to the
//! raw archive when one is given. The account's e-mail address, which Codex names when asked
//! for the account, is masked there: the archive is uploaded to the hub (ADR 0008).

use std::borrow::Cow;
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use colonyctl_protocol::Timestamp;
use colonyctl_protocol::steps::RawSpan;
use serde_json::{Value, json};
use tokio::io::{AsyncBufRead, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;

use crate::RuntimeError;
use crate::archive::{Direction, RawArchive};
use crate::lines::read_line;
use crate::redact::Redactor;

/// How long one write to the agent's stdin may take. An agent that stopped reading its
/// input is treated as gone ([`RuntimeError::SessionEnded`]): nothing may wait on it
/// forever, least of all a stop.
pub(crate) const WRITE_TIMEOUT: Duration = Duration::from_secs(5);

/// How many messages from the agent may wait for the session's pump. When it is full,
/// the reader stops reading, which holds the agent back through its output pipe instead
/// of buffering without limit while the node is stuck (a slow disk, a full outbox).
const INCOMING_CAPACITY: usize = 1024;

/// How many stderr lines are kept for error messages.
const STDERR_TAIL_LINES: usize = 20;

/// The JSON-RPC error code for a method the client does not handle.
pub(crate) const METHOD_NOT_FOUND: i64 = -32601;

/// The writing half, type-erased.
type BoxedWriter = Box<dyn AsyncWrite + Send + Unpin>;

/// Something the agent sent that is not a response to one of our requests.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Incoming {
    /// A notification (`method` without `id`).
    Notification {
        /// The method.
        method: String,
        /// The parameters (`null` when absent).
        params: Value,
        /// Where the line is in the raw archive.
        span: Option<RawSpan>,
        /// When it was read.
        at: Timestamp,
    },
    /// A request from the agent (`method` and `id`); it must be answered.
    Request {
        /// The request id, echoed in the answer.
        id: Value,
        /// The method.
        method: String,
        /// The parameters (`null` when absent).
        params: Value,
        /// Where the line is in the raw archive.
        span: Option<RawSpan>,
        /// When it was read.
        at: Timestamp,
    },
    /// A line that is not a JSON-RPC message.
    Unparsable {
        /// Why.
        error: String,
        /// Where the line is in the raw archive.
        span: Option<RawSpan>,
        /// When it was read.
        at: Timestamp,
    },
}

/// A failed request, before it becomes a [`RuntimeError`].
#[derive(Debug)]
enum Failure {
    /// The agent answered with a JSON-RPC error.
    Error(String),
    /// The agent's output ended.
    Closed,
}

#[derive(Default)]
struct Pending {
    waiting: HashMap<i64, oneshot::Sender<Result<Value, Failure>>>,
    closed: bool,
}

/// The client. Cheap to share (`Arc`); requests may run concurrently.
pub(crate) struct RpcClient {
    writer: tokio::sync::Mutex<Option<BoxedWriter>>,
    pending: Arc<Mutex<Pending>>,
    next_id: AtomicI64,
    archive: Option<RawArchive>,
    stderr_tail: Arc<Mutex<VecDeque<String>>>,
    /// The task reading the agent's output.
    reader: Mutex<Option<JoinHandle<()>>>,
}

impl std::fmt::Debug for RpcClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RpcClient")
            .field("next_id", &self.next_id)
            .finish_non_exhaustive()
    }
}

impl RpcClient {
    /// Starts a client on `reader` (the agent's stdout) and `writer` (its stdin). Returns
    /// the client and the channel of [`Incoming`] messages, which closes when the agent's
    /// output ends. Needs a Tokio runtime.
    pub(crate) fn start<R, W>(
        reader: R,
        writer: W,
        archive: Option<RawArchive>,
    ) -> (Arc<Self>, mpsc::Receiver<Incoming>)
    where
        R: AsyncRead + Send + Unpin + 'static,
        W: AsyncWrite + Send + Unpin + 'static,
    {
        let client = Arc::new(Self {
            writer: tokio::sync::Mutex::new(Some(Box::new(writer))),
            pending: Arc::new(Mutex::new(Pending::default())),
            next_id: AtomicI64::new(1),
            archive: archive.clone(),
            stderr_tail: Arc::new(Mutex::new(VecDeque::new())),
            reader: Mutex::new(None),
        });
        let (incoming, receiver) = mpsc::channel(INCOMING_CAPACITY);
        let pending = Arc::clone(&client.pending);
        let task = tokio::spawn(read_loop(
            BufReader::new(reader),
            archive,
            pending,
            incoming,
        ));
        *client.reader.lock().unwrap_or_else(PoisonError::into_inner) = Some(task);
        (client, receiver)
    }

    /// Archives the agent's stderr line by line and keeps the last lines for error
    /// messages ([`RpcClient::stderr_tail`]).
    /// The returned task ends when stderr closes.
    pub(crate) fn read_stderr<R>(&self, stderr: R) -> JoinHandle<()>
    where
        R: AsyncRead + Send + Unpin + 'static,
    {
        let archive = self.archive.clone();
        let tail = Arc::clone(&self.stderr_tail);
        tokio::spawn(async move {
            let mut reader = BufReader::new(stderr);
            while let Ok(Some(line)) = read_line(&mut reader).await {
                if let Some(archive) = &archive {
                    let _ = archive.append(Direction::Stderr, &line);
                }
                let text = String::from_utf8_lossy(&line).trim_end().to_owned();
                if text.is_empty() {
                    continue;
                }
                let mut tail = tail.lock().unwrap_or_else(PoisonError::into_inner);
                if tail.len() == STDERR_TAIL_LINES {
                    tail.pop_front();
                }
                tail.push_back(text);
            }
        })
    }

    /// The last lines the agent wrote to stderr, joined by newlines.
    pub(crate) fn stderr_tail(&self) -> String {
        let tail = self
            .stderr_tail
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        tail.iter().cloned().collect::<Vec<_>>().join("\n")
    }

    /// Whether the agent's output has ended.
    pub(crate) fn is_closed(&self) -> bool {
        self.pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .closed
    }

    /// Sends a request and waits for its result, at most `timeout`.
    pub(crate) async fn request(
        &self,
        method: &'static str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, RuntimeError> {
        self.send_request(method, params, timeout).await?.await
    }

    /// Writes a request and returns, without waiting for the answer, a future that waits
    /// for its result, at most `timeout` (counted once that future is first polled).
    pub(crate) async fn send_request(
        &self,
        method: &'static str,
        params: Value,
        timeout: Duration,
    ) -> Result<impl Future<Output = Result<Value, RuntimeError>> + Send + 'static, RuntimeError>
    {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (sender, receiver) = oneshot::channel();
        {
            let mut pending = self.pending.lock().unwrap_or_else(PoisonError::into_inner);
            if pending.closed {
                return Err(RuntimeError::SessionEnded);
            }
            pending.waiting.insert(id, sender);
        }
        let message = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
        if let Err(e) = self.write(&message).await {
            self.forget(id);
            return Err(e);
        }
        let pending = Arc::clone(&self.pending);
        Ok(async move {
            match tokio::time::timeout(timeout, receiver).await {
                Ok(Ok(Ok(result))) => Ok(result),
                Ok(Ok(Err(Failure::Error(message)))) => {
                    Err(RuntimeError::Agent(format!("{method}: {message}")))
                }
                Ok(Ok(Err(Failure::Closed))) | Ok(Err(_)) => Err(RuntimeError::SessionEnded),
                Err(_) => {
                    pending
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .waiting
                        .remove(&id);
                    Err(RuntimeError::Timeout(method))
                }
            }
        })
    }

    /// Sends a notification.
    pub(crate) async fn notify(
        &self,
        method: &str,
        params: Option<Value>,
    ) -> Result<(), RuntimeError> {
        let mut message = json!({ "jsonrpc": "2.0", "method": method });
        if let Some(params) = params {
            message["params"] = params;
        }
        self.write(&message).await
    }

    /// Answers a server request with a result.
    pub(crate) async fn respond(&self, id: &Value, result: Value) -> Result<(), RuntimeError> {
        self.write(&json!({ "jsonrpc": "2.0", "id": id, "result": result }))
            .await
    }

    /// Answers a server request with an error.
    pub(crate) async fn respond_error(
        &self,
        id: &Value,
        code: i64,
        message: &str,
    ) -> Result<(), RuntimeError> {
        self.write(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": { "code": code, "message": message }
        }))
        .await
    }

    /// Closes the agent's stdin. Codex app-server exits gracefully when its input ends.
    /// Gives up after `timeout` (a write blocked on an agent that stopped reading holds
    /// the input); the caller then ends the process tree anyway.
    pub(crate) async fn close_stdin(&self, timeout: Duration) {
        let _ = tokio::time::timeout(timeout, async {
            let writer = self.writer.lock().await.take();
            if let Some(mut writer) = writer {
                let _ = writer.shutdown().await;
            }
        })
        .await;
    }

    /// Stops reading the agent's output although it has not ended: the agent exited, but
    /// processes it started still hold its output open. Pending requests fail with
    /// [`RuntimeError::SessionEnded`] and the [`Incoming`] channel closes.
    pub(crate) fn close_output(&self) {
        let task = self
            .reader
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(task) = task {
            task.abort();
        }
        fail_pending(&self.pending);
    }

    fn forget(&self, id: i64) {
        self.pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .waiting
            .remove(&id);
    }

    async fn write(&self, message: &Value) -> Result<(), RuntimeError> {
        let mut line = serde_json::to_vec(message)
            .map_err(|e| RuntimeError::Protocol(format!("cannot encode a message: {e}")))?;
        let mut guard = self.writer.lock().await;
        let Some(writer) = guard.as_mut() else {
            return Err(RuntimeError::SessionEnded);
        };
        if let Some(archive) = &self.archive {
            archive.append(Direction::Sent, &line)?;
        }
        line.push(b'\n');
        let written = tokio::time::timeout(WRITE_TIMEOUT, async {
            writer.write_all(&line).await?;
            writer.flush().await
        })
        .await;
        match written {
            Ok(Ok(())) => Ok(()),
            Ok(Err(e)) => Err(match e.kind() {
                std::io::ErrorKind::BrokenPipe | std::io::ErrorKind::ConnectionReset => {
                    RuntimeError::SessionEnded
                }
                _ => RuntimeError::AgentIo(e),
            }),
            // The agent stopped reading its input; a partly written line leaves the
            // stream unusable, so the input is dropped (closed) as well.
            Err(_) => {
                *guard = None;
                Err(RuntimeError::SessionEnded)
            }
        }
    }
}

/// `line` with the account's e-mail address masked, if it is Codex's answer to
/// `account/read`; any other line as it is. The address is replaced by as many `*`.
fn without_account_email(line: &[u8]) -> Cow<'_, [u8]> {
    const KEY: &[u8] = b"\"email\"";
    if !line.windows(KEY.len()).any(|window| window == KEY) {
        return Cow::Borrowed(line);
    }
    let Ok(message) = serde_json::from_slice::<Value>(line) else {
        return Cow::Borrowed(line);
    };
    let Some(email) = message["result"]["account"]["email"].as_str() else {
        return Cow::Borrowed(line);
    };
    let redactor = Redactor::default();
    redactor.add(email);
    Cow::Owned(redactor.redact(line).into_owned())
}

async fn read_loop<R: AsyncBufRead + Unpin>(
    mut reader: R,
    archive: Option<RawArchive>,
    pending: Arc<Mutex<Pending>>,
    incoming: mpsc::Sender<Incoming>,
) {
    while let Ok(Some(line)) = read_line(&mut reader).await {
        let at = Timestamp::now();
        let span = archive.as_ref().and_then(|archive| {
            archive
                .append(Direction::Recv, &without_account_email(&line))
                .ok()
        });
        let trimmed = line.trim_ascii();
        if trimmed.is_empty() {
            continue;
        }
        let message = match serde_json::from_slice::<Value>(trimmed) {
            Ok(Value::Object(message)) => message,
            Ok(_) => {
                let _ = incoming
                    .send(Incoming::Unparsable {
                        error: "not a JSON object".to_owned(),
                        span,
                        at,
                    })
                    .await;
                continue;
            }
            Err(e) => {
                let _ = incoming
                    .send(Incoming::Unparsable {
                        error: e.to_string(),
                        span,
                        at,
                    })
                    .await;
                continue;
            }
        };
        let method = message
            .get("method")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let id = message.get("id").filter(|id| !id.is_null()).cloned();
        let params = message.get("params").cloned().unwrap_or(Value::Null);
        match (method, id) {
            (Some(method), Some(id)) => {
                let _ = incoming
                    .send(Incoming::Request {
                        id,
                        method,
                        params,
                        span,
                        at,
                    })
                    .await;
            }
            // Notifications nothing reads (output deltas) stay in the archive only.
            (Some(method), None) if !super::parse::is_read(&method) => {}
            (Some(method), None) => {
                let _ = incoming
                    .send(Incoming::Notification {
                        method,
                        params,
                        span,
                        at,
                    })
                    .await;
            }
            (None, Some(id)) => {
                let result = match message.get("error") {
                    Some(error) => Err(Failure::Error(error_message(error))),
                    None => Ok(message.get("result").cloned().unwrap_or(Value::Null)),
                };
                let waiter = id.as_i64().and_then(|id| {
                    pending
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .waiting
                        .remove(&id)
                });
                match waiter {
                    Some(waiter) => {
                        let _ = waiter.send(result);
                    }
                    None => {
                        let _ = incoming
                            .send(Incoming::Unparsable {
                                error: format!("a response to an unknown request id {id}"),
                                span,
                                at,
                            })
                            .await;
                    }
                }
            }
            (None, None) => {
                let _ = incoming
                    .send(Incoming::Unparsable {
                        error: "neither a request, a response nor a notification".to_owned(),
                        span,
                        at,
                    })
                    .await;
            }
        }
    }
    fail_pending(&pending);
}

/// Marks the output as ended and fails every pending request.
fn fail_pending(pending: &Mutex<Pending>) {
    let waiting = {
        let mut pending = pending.lock().unwrap_or_else(PoisonError::into_inner);
        pending.closed = true;
        std::mem::take(&mut pending.waiting)
    };
    for (_, waiter) in waiting {
        let _ = waiter.send(Err(Failure::Closed));
    }
}

fn error_message(error: &Value) -> String {
    let message = error
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or("unknown error");
    match error.get("code").and_then(Value::as_i64) {
        Some(code) => format!("{message} (code {code})"),
        None => message.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, DuplexStream, ReadHalf, WriteHalf};

    struct Server {
        lines: tokio::io::Lines<BufReader<ReadHalf<DuplexStream>>>,
        out: WriteHalf<DuplexStream>,
    }

    impl Server {
        async fn next(&mut self) -> Value {
            let line = self
                .lines
                .next_line()
                .await
                .unwrap_or_else(|e| panic!("{e}"))
                .unwrap_or_else(|| panic!("the client closed its output"));
            serde_json::from_str(&line).unwrap_or_else(|e| panic!("{e}: {line}"))
        }

        async fn send(&mut self, text: &str) {
            self.out
                .write_all(format!("{text}\n").as_bytes())
                .await
                .unwrap_or_else(|e| panic!("{e}"));
        }
    }

    fn pair(archive: Option<RawArchive>) -> (Arc<RpcClient>, mpsc::Receiver<Incoming>, Server) {
        let (client_side, server_side) = tokio::io::duplex(64 * 1024);
        let (client_read, client_write) = tokio::io::split(client_side);
        let (server_read, server_write) = tokio::io::split(server_side);
        let (client, incoming) = RpcClient::start(client_read, client_write, archive);
        let server = Server {
            lines: BufReader::new(server_read).lines(),
            out: server_write,
        };
        (client, incoming, server)
    }

    const SECOND: Duration = Duration::from_secs(5);

    #[tokio::test]
    async fn requests_get_their_own_responses_in_any_order() {
        let (client, _incoming, mut server) = pair(None);
        let first = {
            let client = Arc::clone(&client);
            tokio::spawn(async move { client.request("a/first", json!({"x": 1}), SECOND).await })
        };
        let second = {
            let client = Arc::clone(&client);
            tokio::spawn(async move { client.request("a/second", json!({}), SECOND).await })
        };
        let one = server.next().await;
        let two = server.next().await;
        assert_eq!(one["jsonrpc"], "2.0");
        assert_ne!(one["id"], two["id"]);
        // Answer in reverse order, the second with an error.
        let (first_msg, second_msg) = if one["method"] == "a/first" {
            (one, two)
        } else {
            (two, one)
        };
        assert_eq!(first_msg["params"]["x"], 1);
        server
            .send(&format!(
                r#"{{"id":{},"error":{{"code":-1,"message":"nope"}}}}"#,
                second_msg["id"]
            ))
            .await;
        server
            .send(&format!(
                r#"{{"jsonrpc":"2.0","id":{},"result":{{"ok":true}}}}"#,
                first_msg["id"]
            ))
            .await;
        let first = first.await.unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(first.ok().map(|v| v["ok"].clone()), Some(json!(true)));
        let second = second.await.unwrap_or_else(|e| panic!("{e}"));
        assert!(
            matches!(&second, Err(RuntimeError::Agent(m)) if m.contains("nope") && m.contains("a/second")),
            "{second:?}"
        );
    }

    /// An agent that stopped reading its input cannot block a writer, nor closing the
    /// input, for longer than [`WRITE_TIMEOUT`].
    #[tokio::test]
    async fn a_write_to_an_agent_that_stopped_reading_times_out() {
        let (client_side, _server_side) = tokio::io::duplex(1024);
        let (client_read, client_write) = tokio::io::split(client_side);
        let (client, _incoming) = RpcClient::start(client_read, client_write, None);
        let started = std::time::Instant::now();
        let big = "x".repeat(64 * 1024);
        let result = client.notify("a/big", Some(json!({ "text": big }))).await;
        assert!(
            matches!(result, Err(RuntimeError::SessionEnded)),
            "{result:?}"
        );
        assert!(started.elapsed() < WRITE_TIMEOUT + Duration::from_secs(5));
        // The input is gone; closing it again returns at once.
        let started = std::time::Instant::now();
        client.close_stdin(Duration::from_secs(1)).await;
        assert!(started.elapsed() < Duration::from_secs(1));
        assert!(matches!(
            client.notify("a/next", None).await,
            Err(RuntimeError::SessionEnded)
        ));
    }

    /// Notifications nothing reads (output deltas) are archived but never queued, and a
    /// full queue holds the reader back instead of growing.
    #[tokio::test]
    async fn unread_notifications_are_only_archived_and_the_queue_is_bounded() {
        let (_client, mut incoming, mut server) = pair(None);
        for _ in 0..(INCOMING_CAPACITY + 100) {
            server
                .send(
                    r#"{"jsonrpc":"2.0","method":"item/commandExecution/outputDelta","params":{}}"#,
                )
                .await;
        }
        server
            .send(r#"{"jsonrpc":"2.0","method":"turn/started","params":{"threadId":"t"}}"#)
            .await;
        let first = tokio::time::timeout(SECOND, incoming.recv()).await;
        assert!(
            matches!(&first, Ok(Some(Incoming::Notification { method, .. })) if method == "turn/started"),
            "{first:?}"
        );
        // Kept notifications beyond the capacity wait in the agent's pipe.
        for _ in 0..(INCOMING_CAPACITY + 10) {
            server
                .send(r#"{"jsonrpc":"2.0","method":"warning","params":{"message":"w"}}"#)
                .await;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(incoming.len() <= INCOMING_CAPACITY);
        let mut received = 0;
        while tokio::time::timeout(Duration::from_secs(2), incoming.recv())
            .await
            .ok()
            .flatten()
            .is_some()
        {
            received += 1;
            if received == INCOMING_CAPACITY + 10 {
                break;
            }
        }
        assert_eq!(received, INCOMING_CAPACITY + 10);
    }

    #[tokio::test]
    async fn notifications_and_server_requests_are_delivered() {
        let (client, mut incoming, mut server) = pair(None);
        server
            .send(r#"{"jsonrpc":"2.0","method":"turn/started","params":{"threadId":"t"}}"#)
            .await;
        server
            .send(r#"{"jsonrpc":"2.0","id":"req-7","method":"item/tool/requestUserInput","params":{}}"#)
            .await;
        server.send("this is not json").await;
        server.send("").await;
        server.send(r#"{"id":999,"result":{}}"#).await;
        let Some(Incoming::Notification { method, params, .. }) = incoming.recv().await else {
            panic!("expected a notification");
        };
        assert_eq!(method, "turn/started");
        assert_eq!(params["threadId"], "t");
        let Some(Incoming::Request { id, method, .. }) = incoming.recv().await else {
            panic!("expected a request");
        };
        assert_eq!(method, "item/tool/requestUserInput");
        assert!(matches!(
            incoming.recv().await,
            Some(Incoming::Unparsable { .. })
        ));
        assert!(
            matches!(incoming.recv().await, Some(Incoming::Unparsable { error, .. }) if error.contains("999"))
        );

        client
            .respond(&id, json!({"answers": {}}))
            .await
            .unwrap_or_else(|e| panic!("{e}"));
        let answer = server.next().await;
        assert_eq!(answer["id"], "req-7");
        assert_eq!(answer["result"], json!({"answers": {}}));
        client
            .respond_error(&json!(3), METHOD_NOT_FOUND, "unsupported")
            .await
            .unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(server.next().await["error"]["code"], METHOD_NOT_FOUND);
        client
            .notify("initialized", None)
            .await
            .unwrap_or_else(|e| panic!("{e}"));
        let note = server.next().await;
        assert_eq!(note["method"], "initialized");
        assert!(note.get("id").is_none() && note.get("params").is_none());
    }

    #[tokio::test]
    async fn a_closed_output_fails_pending_and_later_requests_at_once() {
        let (client, mut incoming, mut server) = pair(None);
        let waiting = {
            let client = Arc::clone(&client);
            tokio::spawn(async move {
                client
                    .request("initialize", json!({}), Duration::from_secs(60))
                    .await
            })
        };
        let _ = server.next().await;
        drop(server);
        let started = tokio::time::Instant::now();
        let result = waiting.await.unwrap_or_else(|e| panic!("{e}"));
        assert!(
            matches!(result, Err(RuntimeError::SessionEnded)),
            "{result:?}"
        );
        assert!(started.elapsed() < Duration::from_secs(5));
        assert!(incoming.recv().await.is_none());
        assert!(client.is_closed());
        assert!(matches!(
            client.request("thread/start", json!({}), SECOND).await,
            Err(RuntimeError::SessionEnded)
        ));
    }

    #[tokio::test]
    async fn requests_time_out() {
        let (client, _incoming, mut server) = pair(None);
        let result = client
            .request("account/read", json!({}), Duration::from_millis(50))
            .await;
        assert!(
            matches!(result, Err(RuntimeError::Timeout("account/read"))),
            "{result:?}"
        );
        // A late answer is not mistaken for another request's.
        let late = server.next().await;
        server
            .send(&format!(r#"{{"id":{},"result":{{}}}}"#, late["id"]))
            .await;
    }

    #[tokio::test]
    async fn closing_stdin_ends_writes() {
        let (client, _incoming, mut server) = pair(None);
        client.close_stdin(SECOND).await;
        assert!(server.lines.next_line().await.ok().flatten().is_none());
        assert!(matches!(
            client.notify("initialized", None).await,
            Err(RuntimeError::SessionEnded)
        ));
    }

    #[tokio::test]
    async fn the_accounts_email_address_is_masked_in_the_archive() {
        use crate::archive::{RawHeader, RawRecord, read_archive};
        use colonyctl_protocol::domain::RuntimeId;
        use colonyctl_protocol::ids::{AttemptNo, JobId, LeaseEpoch};

        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let path = dir.path().join("protocol.ndjson");
        let header = RawHeader::new(
            JobId::new(1),
            AttemptNo::FIRST,
            LeaseEpoch::new(1),
            RuntimeId::Codex,
        );
        let archive = RawArchive::create(&path, &header, Redactor::default())
            .unwrap_or_else(|e| panic!("{e}"));
        let (client, _incoming, mut server) = pair(Some(archive));
        let request = {
            let client = Arc::clone(&client);
            tokio::spawn(async move { client.request("account/read", json!({}), SECOND).await })
        };
        let sent = server.next().await;
        let answer = format!(
            r#"{{"id":{},"result":{{"account":{{"type":"chatgpt","email":"user@example.test","planType":"pro"}}}}}}"#,
            sent["id"]
        );
        server.send(&answer).await;
        // The caller gets the answer as it was sent.
        let result = request
            .await
            .unwrap_or_else(|e| panic!("{e}"))
            .unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(result["account"]["email"], "user@example.test");

        let entries = read_archive(&path).unwrap_or_else(|e| panic!("{e}"));
        let received: Vec<String> = entries
            .iter()
            .filter_map(|e| match &e.record {
                Ok(RawRecord::Line(line)) if line.dir == Direction::Recv => line.text.clone(),
                _ => None,
            })
            .collect();
        assert_eq!(
            received,
            [answer.replace("user@example.test", &"*".repeat("user@example.test".len()))]
        );
    }

    #[tokio::test]
    async fn every_line_is_archived_in_both_directions() {
        use crate::archive::{RawHeader, RawRecord, read_archive};
        use colonyctl_protocol::domain::RuntimeId;
        use colonyctl_protocol::ids::{AttemptNo, JobId, LeaseEpoch};

        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let path = dir.path().join("protocol.ndjson");
        let header = RawHeader::new(
            JobId::new(1),
            AttemptNo::FIRST,
            LeaseEpoch::new(1),
            RuntimeId::Codex,
        );
        let archive = RawArchive::create(&path, &header, Redactor::default())
            .unwrap_or_else(|e| panic!("{e}"));
        let (client, mut incoming, mut server) = pair(Some(archive));
        let (stderr_client, mut stderr_server) = tokio::io::duplex(1024);
        client.read_stderr(stderr_client);
        stderr_server
            .write_all(b"warning: something\n")
            .await
            .unwrap_or_else(|e| panic!("{e}"));
        drop(stderr_server);

        let request = {
            let client = Arc::clone(&client);
            tokio::spawn(async move { client.request("initialize", json!({}), SECOND).await })
        };
        let sent = server.next().await;
        server
            .send(r#"{"method":"warning","params":{"message":"x"}}"#)
            .await;
        server
            .send(&format!(r#"{{"id":{},"result":{{}}}}"#, sent["id"]))
            .await;
        let _ = request.await;
        let Some(Incoming::Notification { span, .. }) = incoming.recv().await else {
            panic!("expected a notification");
        };
        let span = span.unwrap_or_else(|| panic!("no span"));
        // The stderr reader runs on its own; wait for its line.
        for _ in 0..100 {
            if !client.stderr_tail().is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(client.stderr_tail(), "warning: something");

        let entries = read_archive(&path).unwrap_or_else(|e| panic!("{e}"));
        let lines: Vec<(Direction, String)> = entries
            .iter()
            .filter_map(|e| match &e.record {
                Ok(RawRecord::Line(line)) => {
                    Some((line.dir, line.text.clone().unwrap_or_default()))
                }
                _ => None,
            })
            .collect();
        assert!(
            lines
                .iter()
                .any(|(d, t)| *d == Direction::Sent && t.contains("initialize"))
        );
        assert!(
            lines
                .iter()
                .any(|(d, t)| *d == Direction::Recv && t.contains("\"result\""))
        );
        assert!(
            lines
                .iter()
                .any(|(d, t)| *d == Direction::Stderr && t == "warning: something")
        );
        assert!(entries.iter().any(|e| e.span == span));
    }
}
