//! The node's OpenTelemetry receiver (architecture §9.1, ADR 0023).
//!
//! An HTTP server on `127.0.0.1` (any free port), started with the node unless
//! `[node] telemetry = false`. Every attempt gets an endpoint of its own while it is
//! prepared, `http://127.0.0.1:<port>/otlp/<token>` with a random 32-byte token, which the
//! runtime points the agent's exporters at; records are attributed to the attempt by the
//! endpoint they arrive on. It speaks OTLP/HTTP like a collector: `POST
//! .../v1/logs|metrics|traces`, `application/x-protobuf` (and `application/json`),
//! optionally `Content-Encoding: gzip`, at most [`MAX_REQUEST_BYTES`] (also once
//! decompressed); the answer is an empty `Export*ServiceResponse`. An unknown token gets
//! 404. No gRPC.
//!
//! Each request is
//!
//! 1. appended to the attempt's archive `otel/otlp.bin` ([`ARCHIVE_FILE_NAME`]),
//!    decompressed, with the values of [personal
//!    attributes](colonyctl_runtimes::telemetry::is_personal_attribute) and known secrets
//!    masked byte for byte (same length, so the archive still decodes). `collect {otel}`
//!    uploads it as an `otel` artifact once the endpoint is closed. Records are
//!    `u32` big-endian header length, the header (JSON: `signal`, `receivedAt`,
//!    `contentType`, `gzip`), `u32` big-endian body length, the body. The archive stops
//!    growing at [`MAX_ARCHIVE_BYTES`], with one notice; later requests still become
//!    events;
//! 2. turned into `otel` events, one per request (split when larger than the event limit),
//!    with only the attributes the runtime's [`TelemetryMapper`] allows and never a personal
//!    one; strings are cut to [`MAX_ATTRIBUTE_BYTES`];
//! 3. read by the mapper: usage records become `usage` events, and the account id
//!    becomes `session_info {sessionId, accountHmac}` (`HMAC-SHA256(welcome.accountHmacKey,
//!    id)`; the id itself never leaves the node), sent when the endpoint closes, with the
//!    attempt's session id if the node knows it ([`SessionLink`]). When the records name
//!    different account ids, no HMAC is sent, but a notice.
//!
//! The endpoint's token is no secret from other local users: Codex gets the endpoint on
//! its command line, which `ps` shows them on Unix. What they can send there is bounded:
//! the archive by its cap, the account by the check for different ids, and requests and
//! events by the node's limits (architecture §10).
//!
//! An endpoint is closed [`RETIRE_DELAY`] after its attempt ended (its process tree
//! confirmed gone, or given up on), so that the agent's last export arrives. Then, if the
//! runtime maps telemetry to usage, the node sends `usage_summary {source: otel}`.

mod convert;

use std::collections::{HashMap, HashSet};
use std::io::{Read, Write};
use std::net::{Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, RwLock};
use std::time::Duration;

use axum::Router;
use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, Path, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use colonyctl_protocol::Timestamp;
use colonyctl_protocol::ids::{AttemptNo, JobId, LeaseEpoch, SessionId};
use colonyctl_protocol::node::auth::{AccountHmac, AccountHmacKey};
use colonyctl_protocol::node::limits::MAX_EVENT_BYTES;
use colonyctl_protocol::node::{
    KnownEvent, NoticeEvent, NoticeLevel, OtelEvent, OtelRecord, OtelSignal, SessionInfoEvent,
    UsageEvent, UsageSummaryEvent,
};
use colonyctl_protocol::steps::truncate_text;
use colonyctl_protocol::usage::UsageSource;
use colonyctl_runtimes::io::limit_raw_usage;
use colonyctl_runtimes::telemetry::is_personal_attribute;
use colonyctl_runtimes::{JobDir, Redactor, TelemetryEndpoint, TelemetryMapper, TelemetryRecord};
use serde_json::{Map, Value};
use tokio::sync::watch;
use tokio::task::JoinHandle;

use crate::store::{ENVELOPE_OVERHEAD, Store};
use crate::writer::EventQueue;

/// The largest request body accepted, before and after decompression (413 otherwise).
pub(crate) const MAX_REQUEST_BYTES: usize = 4 * 1024 * 1024;

/// How long an endpoint stays open after its attempt ended.
pub(crate) const RETIRE_DELAY: Duration = Duration::from_secs(10);

/// The archive of an attempt's requests, in the job directory's `otel/`.
pub(crate) const ARCHIVE_FILE_NAME: &str = "otlp.bin";

/// The largest an attempt's archive grows; later requests are not archived.
pub(crate) const MAX_ARCHIVE_BYTES: u64 = 256 * 1024 * 1024;

/// The media type of the uploaded archive.
pub(crate) const ARCHIVE_MEDIA_TYPE: &str = "application/octet-stream";

/// Attribute strings longer than this are cut (the event is marked `truncated`).
pub(crate) const MAX_ATTRIBUTE_BYTES: usize = 4 * 1024;

/// Bodies larger than this, serialised, are left out (the event is marked `truncated`).
const MAX_BODY_BYTES: usize = 1024;

/// Room for an `otel` event's records: the event limit minus the envelope and a margin.
const EVENT_BUDGET: usize = MAX_EVENT_BYTES - ENVELOPE_OVERHEAD - 1024;

/// The resource attributes an attempt's telemetry gets.
pub(crate) const JOB_ID_ATTRIBUTE: &str = "colonyctl.job_id";
/// See [`JOB_ID_ATTRIBUTE`].
pub(crate) const ATTEMPT_ATTRIBUTE: &str = "colonyctl.attempt";

/// The attempt an endpoint belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Owner {
    pub job: JobId,
    pub attempt: AttemptNo,
    pub epoch: LeaseEpoch,
}

/// What the receiver shares with the node.
struct Shared {
    /// Open endpoints by token.
    endpoints: Mutex<HashMap<String, Arc<Endpoint>>>,
    /// Endpoints not closed yet, by lease epoch, to wait for ([`Receiver::wait_closed`]).
    closing: Mutex<HashMap<u64, watch::Receiver<bool>>>,
    events: EventQueue,
    store: Arc<Store>,
    account_key: Arc<RwLock<Option<AccountHmacKey>>>,
    /// The largest an attempt's archive grows ([`MAX_ARCHIVE_BYTES`]; less in tests).
    archive_limit: u64,
}

impl Shared {
    fn endpoints(&self) -> MutexGuard<'_, HashMap<String, Arc<Endpoint>>> {
        self.endpoints
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn closing(&self) -> MutexGuard<'_, HashMap<u64, watch::Receiver<bool>>> {
        self.closing.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn redactor(&self) -> &Redactor {
        self.store.redactor()
    }

    /// Forgets an endpoint and wakes whoever waits for it to close.
    fn forget(&self, token: &str, endpoint: &Endpoint) {
        self.endpoints().remove(token);
        endpoint.closed.send_replace(true);
        self.closing().remove(&endpoint.owner.epoch.get());
    }
}

/// One attempt's endpoint.
struct Endpoint {
    owner: Owner,
    archive: PathBuf,
    mapper: Option<Arc<dyn TelemetryMapper>>,
    state: tokio::sync::Mutex<EndpointState>,
    closed: watch::Sender<bool>,
}

/// What an endpoint learnt so far. Requests take it one at a time, so records are read
/// in the order they arrive.
#[derive(Default)]
struct EndpointState {
    /// Usage records sent.
    usage_records: u64,
    /// The vendor's request ids of the usage records sent: an exporter that got no answer
    /// in time sends its batch again, and the hub stores a request once.
    usage_ids: HashSet<String>,
    /// The values of personal attributes seen, masked in the archive.
    personal: Redactor,
    /// Bytes appended to the archive.
    archived: u64,
    /// The archive reached [`MAX_ARCHIVE_BYTES`] (the notice was sent).
    archive_full: bool,
    /// The first account id the records named.
    account: Option<String>,
    /// A record named another account id than [`Self::account`].
    accounts_differ: bool,
    /// The account was dealt with: its HMAC or the notice sent.
    account_sent: bool,
    /// The attempt's agent session, once the node knows it ([`SessionLink::set`]).
    session_id: Option<SessionId>,
    closed: bool,
}

/// The running receiver.
pub(crate) struct Receiver {
    addr: SocketAddr,
    shared: Arc<Shared>,
    server: Mutex<Option<JoinHandle<()>>>,
}

impl std::fmt::Debug for Receiver {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Receiver")
            .field("addr", &self.addr)
            .finish_non_exhaustive()
    }
}

impl Receiver {
    /// Binds `127.0.0.1` on a free port and serves in a background task.
    pub async fn start(
        events: EventQueue,
        store: Arc<Store>,
        account_key: Arc<RwLock<Option<AccountHmacKey>>>,
    ) -> std::io::Result<Arc<Self>> {
        Self::start_with(events, store, account_key, MAX_ARCHIVE_BYTES).await
    }

    /// [`Self::start`] with another archive limit.
    async fn start_with(
        events: EventQueue,
        store: Arc<Store>,
        account_key: Arc<RwLock<Option<AccountHmacKey>>>,
        archive_limit: u64,
    ) -> std::io::Result<Arc<Self>> {
        let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        let addr = listener.local_addr()?;
        let shared = Arc::new(Shared {
            endpoints: Mutex::new(HashMap::new()),
            closing: Mutex::new(HashMap::new()),
            events,
            store,
            account_key,
            archive_limit,
        });
        let app = Router::new()
            .route("/otlp/{token}/v1/{signal}", post(export))
            .layer(DefaultBodyLimit::max(MAX_REQUEST_BYTES))
            .with_state(shared.clone());
        let server = tokio::spawn(async move {
            if let Err(e) = axum::serve(listener, app).await {
                tracing::warn!(error = %e, "the telemetry receiver stopped");
            }
        });
        tracing::info!(%addr, "telemetry receiver listening");
        Ok(Arc::new(Self {
            addr,
            shared,
            server: Mutex::new(Some(server)),
        }))
    }

    /// The bound address.
    #[cfg(test)]
    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    /// Opens an endpoint for an attempt whose job directory is `dir`. It closes when the
    /// registration is retired ([`Registration::retire_after`]) or dropped.
    pub fn register(
        &self,
        owner: Owner,
        dir: &JobDir,
        mapper: Option<Arc<dyn TelemetryMapper>>,
    ) -> Registration {
        let mut bytes = [0u8; 32];
        rand::fill(&mut bytes[..]);
        let token: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
        let (closed, closed_rx) = watch::channel(false);
        let endpoint = Arc::new(Endpoint {
            owner,
            archive: dir.telemetry_dir().join(ARCHIVE_FILE_NAME),
            mapper,
            state: tokio::sync::Mutex::new(EndpointState::default()),
            closed,
        });
        self.shared
            .endpoints()
            .insert(token.clone(), endpoint.clone());
        self.shared.closing().insert(owner.epoch.get(), closed_rx);
        Registration {
            base_url: format!("http://{}/otlp/{token}", self.addr),
            token,
            endpoint,
            shared: self.shared.clone(),
            retired: false,
        }
    }

    /// Returns once the endpoint of the attempt with lease epoch `epoch` is closed, at
    /// once if it has none (any more).
    pub async fn wait_closed(&self, epoch: LeaseEpoch) {
        let closing = self.shared.closing().get(&epoch.get()).cloned();
        if let Some(mut closing) = closing {
            // An error means the endpoint is gone, which is closed too.
            let _ = closing.wait_for(|closed| *closed).await;
        }
    }

    /// Stops serving.
    pub fn shutdown(&self) {
        if let Some(server) = self
            .server
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
        {
            server.abort();
        }
    }
}

impl Drop for Receiver {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// An attempt's open endpoint. Dropping it closes the endpoint at once, without a
/// `usage_summary` (the attempt was rejected, or the node is shutting down).
pub(crate) struct Registration {
    token: String,
    base_url: String,
    endpoint: Arc<Endpoint>,
    shared: Arc<Shared>,
    retired: bool,
}

impl Registration {
    /// What the runtime points the agent at: the base URL and the resource attributes
    /// `colonyctl.job_id` and `colonyctl.attempt`.
    pub fn endpoint(&self) -> TelemetryEndpoint {
        let owner = self.endpoint.owner;
        TelemetryEndpoint {
            base_url: self.base_url.clone(),
            resource_attributes: vec![
                (JOB_ID_ATTRIBUTE.to_owned(), owner.job.get().to_string()),
                (
                    ATTEMPT_ATTRIBUTE.to_owned(),
                    owner.attempt.get().to_string(),
                ),
            ],
        }
    }

    /// What the node uses to tell the endpoint the attempt's session id.
    pub fn session_link(&self) -> SessionLink {
        SessionLink {
            endpoint: self.endpoint.clone(),
        }
    }

    /// Closes the endpoint after `delay`: waits for requests still being handled, sends the
    /// account HMAC ([`send_account`]), and reports the telemetry usage source complete
    /// (`usage_summary`) if the runtime maps usage.
    pub async fn retire_after(mut self, delay: Duration) {
        tokio::time::sleep(delay).await;
        self.shared.endpoints().remove(&self.token);
        let mut state = self.endpoint.state.lock().await;
        state.closed = true;
        send_account(&self.shared, &self.endpoint, &mut state).await;
        if self
            .endpoint
            .mapper
            .as_ref()
            .is_some_and(|m| m.maps_usage())
        {
            let owner = self.endpoint.owner;
            let dropped = self
                .shared
                .store
                .take_dropped_usage(owner.epoch, UsageSource::Otel);
            let summary = KnownEvent::UsageSummary(UsageSummaryEvent {
                job: owner.job,
                attempt: owner.attempt,
                lease_epoch: owner.epoch,
                source: UsageSource::Otel,
                records: state.usage_records.saturating_sub(dropped),
                dropped,
            });
            self.shared.events.push(summary.into()).await;
        }
        drop(state);
        self.shared.forget(&self.token, &self.endpoint);
        self.retired = true;
        tracing::debug!(job = %self.endpoint.owner.job, "telemetry endpoint closed");
    }
}

impl Drop for Registration {
    fn drop(&mut self) {
        if !self.retired {
            self.shared.forget(&self.token, &self.endpoint);
        }
    }
}

/// Tells an endpoint its attempt's session id, so that the `session_info` it sends when
/// it closes carries it: the hub attaches the account HMAC to the session row.
#[derive(Clone)]
pub(crate) struct SessionLink {
    endpoint: Arc<Endpoint>,
}

impl std::fmt::Debug for SessionLink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SessionLink")
            .field("owner", &self.endpoint.owner)
            .finish_non_exhaustive()
    }
}

impl SessionLink {
    /// Records the session id.
    pub async fn set(&self, session_id: SessionId) {
        let mut state = self.endpoint.state.lock().await;
        state.session_id = Some(session_id);
    }
}

/// How a request body is encoded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Format {
    Protobuf,
    Json,
}

impl Format {
    fn from_headers(headers: &HeaderMap) -> Option<Self> {
        let value = headers.get(header::CONTENT_TYPE)?.to_str().ok()?;
        let media = value.split(';').next()?.trim().to_ascii_lowercase();
        match media.as_str() {
            "application/x-protobuf" | "application/protobuf" => Some(Self::Protobuf),
            "application/json" => Some(Self::Json),
            _ => None,
        }
    }

    fn media_type(self) -> &'static str {
        match self {
            Self::Protobuf => "application/x-protobuf",
            Self::Json => "application/json",
        }
    }
}

fn parse_signal(path: &str) -> Option<OtelSignal> {
    match path {
        "logs" => Some(OtelSignal::Logs),
        "metrics" => Some(OtelSignal::Metrics),
        "traces" => Some(OtelSignal::Traces),
        _ => None,
    }
}

fn signal_name(signal: OtelSignal) -> &'static str {
    match signal {
        OtelSignal::Metrics => "metrics",
        OtelSignal::Traces => "traces",
        _ => "logs",
    }
}

/// `POST /otlp/{token}/v1/{signal}`.
async fn export(
    State(shared): State<Arc<Shared>>,
    Path((token, signal)): Path<(String, String)>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let Some(signal) = parse_signal(&signal) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let Some(endpoint) = shared.endpoints().get(&token).cloned() else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let Some(format) = Format::from_headers(&headers) else {
        return StatusCode::UNSUPPORTED_MEDIA_TYPE.into_response();
    };
    let (body, gzip) = match decode_body(&headers, body) {
        Ok(decoded) => decoded,
        Err(status) => return status.into_response(),
    };
    let mut state = endpoint.state.lock().await;
    if state.closed {
        return StatusCode::NOT_FOUND.into_response();
    }
    let records = decode_records(signal, format, &body);
    if let Ok(records) = &records {
        learn_personal_values(&state.personal, records);
    }
    archive(&shared, &endpoint, &mut state, signal, format, gzip, &body).await;
    let records = match records {
        Ok(records) => records,
        Err(e) => {
            tracing::debug!(error = %e, job = %endpoint.owner.job, "an unreadable telemetry request");
            return (StatusCode::BAD_REQUEST, e).into_response();
        }
    };
    handle_records(&shared, &endpoint, &mut state, signal, records).await;
    drop(state);
    accepted(format)
}

/// The body decompressed if `Content-Encoding` says gzip, and whether it was.
fn decode_body(headers: &HeaderMap, body: Bytes) -> Result<(Bytes, bool), StatusCode> {
    let encoding = headers
        .get(header::CONTENT_ENCODING)
        .map(|value| value.to_str().map(|v| v.trim().to_ascii_lowercase()));
    match encoding {
        None => Ok((body, false)),
        Some(Ok(encoding)) if encoding.is_empty() || encoding == "identity" => Ok((body, false)),
        Some(Ok(encoding)) if encoding == "gzip" => {
            let mut decoded = Vec::new();
            flate2::read::GzDecoder::new(&body[..])
                .take(MAX_REQUEST_BYTES as u64 + 1)
                .read_to_end(&mut decoded)
                .map_err(|_| StatusCode::BAD_REQUEST)?;
            if decoded.len() > MAX_REQUEST_BYTES {
                return Err(StatusCode::PAYLOAD_TOO_LARGE);
            }
            Ok((Bytes::from(decoded), true))
        }
        Some(_) => Err(StatusCode::UNSUPPORTED_MEDIA_TYPE),
    }
}

fn decode<T>(format: Format, body: &[u8]) -> Result<T, String>
where
    T: prost::Message + Default + serde::de::DeserializeOwned,
{
    match format {
        Format::Protobuf => T::decode(body).map_err(|e| format!("invalid protobuf: {e}")),
        Format::Json => serde_json::from_slice(body).map_err(|e| format!("invalid JSON: {e}")),
    }
}

/// The records of an export request.
fn decode_records(
    signal: OtelSignal,
    format: Format,
    body: &[u8],
) -> Result<Vec<TelemetryRecord>, String> {
    Ok(match signal {
        OtelSignal::Metrics => convert::metrics(decode(format, body)?),
        OtelSignal::Traces => convert::traces(decode(format, body)?),
        _ => convert::logs(decode(format, body)?),
    })
}

/// Registers the values of personal attributes for masking.
fn learn_personal_values(personal: &Redactor, records: &[TelemetryRecord]) {
    for record in records {
        for (name, value) in record.attributes.iter().chain(&record.resource) {
            if !is_personal_attribute(name) {
                continue;
            }
            match value {
                Value::String(text) => personal.add(text),
                Value::Number(number) => personal.add(&number.to_string()),
                _ => {}
            }
        }
    }
}

/// Appends one request to the attempt's archive, masked, unless the archive would grow
/// beyond its limit ([`MAX_ARCHIVE_BYTES`]): then it stops growing, and the first request
/// it refuses sends a notice.
async fn archive(
    shared: &Shared,
    endpoint: &Endpoint,
    state: &mut EndpointState,
    signal: OtelSignal,
    format: Format,
    gzip: bool,
    body: &[u8],
) {
    if state.archive_full {
        return;
    }
    let record = match archive_record(
        shared.redactor(),
        &state.personal,
        signal,
        format,
        gzip,
        body,
    ) {
        Ok(record) => record,
        Err(e) => {
            tracing::warn!(error = %e, job = %endpoint.owner.job, "cannot archive a telemetry request");
            return;
        }
    };
    let size = record.len() as u64;
    if state.archived.saturating_add(size) > shared.archive_limit {
        state.archive_full = true;
        let message = format!(
            "the attempt's telemetry archive reached its limit of {} bytes: later telemetry \
             requests are not archived, their records are still sent",
            shared.archive_limit
        );
        let event = notice(endpoint.owner, "telemetry_archive_full", message);
        shared.events.push(event.into()).await;
        return;
    }
    let appended = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&endpoint.archive)
        .and_then(|mut file| file.write_all(&record));
    match appended {
        Ok(()) => state.archived += size,
        Err(e) => {
            tracing::warn!(error = %e, job = %endpoint.owner.job, "cannot archive a telemetry request");
        }
    }
}

/// A warning notice about the attempt.
fn notice(owner: Owner, code: &str, message: String) -> KnownEvent {
    KnownEvent::Notice(NoticeEvent {
        level: NoticeLevel::Warning,
        code: code.to_owned(),
        message,
        job: Some(owner.job),
        attempt: Some(owner.attempt),
        lease_epoch: Some(owner.epoch),
        truncated: false,
    })
}

/// One request as an archive record, masked.
fn archive_record(
    secrets: &Redactor,
    personal: &Redactor,
    signal: OtelSignal,
    format: Format,
    gzip: bool,
    body: &[u8],
) -> std::io::Result<Vec<u8>> {
    let masked = secrets.redact(body);
    let masked = personal.redact(&masked);
    let header = serde_json::json!({
        "signal": signal_name(signal),
        "receivedAt": Timestamp::now(),
        "contentType": format.media_type(),
        "gzip": gzip,
    })
    .to_string();
    let length = |n: usize| {
        u32::try_from(n)
            .map(u32::to_be_bytes)
            .map_err(|_| std::io::Error::other("record too large"))
    };
    let mut record = Vec::with_capacity(8 + header.len() + masked.len());
    record.extend_from_slice(&length(header.len())?);
    record.extend_from_slice(header.as_bytes());
    record.extend_from_slice(&length(masked.len())?);
    record.extend_from_slice(&masked);
    Ok(record)
}

/// Maps, filters and sends the records of one request.
async fn handle_records(
    shared: &Shared,
    endpoint: &Endpoint,
    state: &mut EndpointState,
    signal: OtelSignal,
    records: Vec<TelemetryRecord>,
) {
    let owner = endpoint.owner;
    let mapper = endpoint.mapper.as_deref();
    let mut forwarded = Vec::with_capacity(records.len());
    let mut truncated = false;
    for record in &records {
        if let Some(mapper) = mapper {
            let mapping = mapper.map(record, state.usage_records + 1);
            if let Some(mut usage) = mapping.usage
                && (usage.request_id_derived || state.usage_ids.insert(usage.request_id.clone()))
            {
                usage.raw_usage_json = limit_raw_usage(usage.raw_usage_json, shared.redactor());
                let event = KnownEvent::Usage(UsageEvent {
                    job: owner.job,
                    attempt: owner.attempt,
                    lease_epoch: owner.epoch,
                    record: usage,
                });
                shared.events.push(event.into()).await;
                state.usage_records += 1;
            }
            if let Some(account) = mapping.account_id {
                match &state.account {
                    None => state.account = Some(account),
                    Some(first) => state.accounts_differ |= *first != account,
                }
            }
        }
        let (record, cut) = forward(record, mapper);
        truncated |= cut;
        forwarded.push(record);
    }
    for event in otel_events(owner, signal, forwarded, truncated) {
        shared.events.push(event.into()).await;
    }
}

/// When the endpoint closes, once every record arrived: sends `session_info {sessionId,
/// accountHmac}` with the account id the records named and the attempt's session id (none
/// if the agent never reported its session), if the hub's key is known. When the records
/// named different account ids, for example because another local user sent records to
/// the endpoint, no account is sent, but a notice.
async fn send_account(shared: &Shared, endpoint: &Endpoint, state: &mut EndpointState) {
    if state.account_sent {
        return;
    }
    if state.accounts_differ {
        let event = notice(
            endpoint.owner,
            "telemetry_accounts_differ",
            "the attempt's telemetry named different account ids: no account is recorded for \
             it"
            .to_owned(),
        );
        shared.events.push(event.into()).await;
        state.account_sent = true;
        state.account = None;
        return;
    }
    let Some(account) = &state.account else {
        return;
    };
    let key = *shared
        .account_key
        .read()
        .unwrap_or_else(PoisonError::into_inner);
    let Some(hmac) = key
        .and_then(|key| key.account_hmac(account).ok())
        .and_then(|hex| hex.parse::<AccountHmac>().ok())
    else {
        return;
    };
    let owner = endpoint.owner;
    let event = KnownEvent::SessionInfo(SessionInfoEvent {
        job: owner.job,
        attempt: owner.attempt,
        lease_epoch: owner.epoch,
        session_id: state.session_id.clone(),
        cli_version: None,
        model: None,
        billing_mode: None,
        account_hmac: Some(hmac),
        env_fingerprint: None,
        env_fingerprint_json: None,
        active_mcp: None,
        truncated: false,
    });
    shared.events.push(event.into()).await;
    state.account_sent = true;
    state.account = None;
}

/// A record as it leaves the node: the allowed attributes (the resource's, then the
/// record's), never a personal one; a log record's body only if the mapper allows it
/// (metric and span bodies are numbers the node built); long strings cut. Returns whether
/// something was cut or left out for size.
fn forward(record: &TelemetryRecord, mapper: Option<&dyn TelemetryMapper>) -> (OtelRecord, bool) {
    let keep =
        |name: &str| !is_personal_attribute(name) && mapper.is_some_and(|m| m.keep_attribute(name));
    let mut cut = false;
    let mut attributes = Map::new();
    for (name, value) in record.resource.iter().chain(&record.attributes) {
        if keep(name) {
            let mut value = value.clone();
            cut |= cut_strings(&mut value, MAX_ATTRIBUTE_BYTES);
            attributes.insert(name.clone(), value);
        }
    }
    let body_allowed =
        record.signal != OtelSignal::Logs || mapper.is_some_and(|m| m.keep_body(record));
    let body = record.body.clone().filter(|_| body_allowed).filter(|body| {
        let fits = body.to_string().len() <= MAX_BODY_BYTES;
        cut |= !fits;
        fits
    });
    let (name, name_cut) = truncate_text(&record.name, MAX_ATTRIBUTE_BYTES);
    cut |= name_cut;
    (
        OtelRecord {
            name: name.to_owned(),
            time: record.time,
            attributes,
            value: record.value.clone(),
            body,
        },
        cut,
    )
}

/// Cuts every string in `value` to `max` bytes; returns whether one was cut.
fn cut_strings(value: &mut Value, max: usize) -> bool {
    match value {
        Value::String(text) => {
            let (kept, cut) = truncate_text(text, max);
            if cut {
                *text = kept.to_owned();
            }
            cut
        }
        Value::Array(items) => items
            .iter_mut()
            .fold(false, |cut, item| cut_strings(item, max) | cut),
        Value::Object(map) => map
            .values_mut()
            .fold(false, |cut, item| cut_strings(item, max) | cut),
        _ => false,
    }
}

/// The `otel` events of one request: as few as fit within the event limit. A record too
/// large on its own loses its attributes and body. `truncated` marks every event of the
/// request; an event that holds a record cut here is marked too.
fn otel_events(
    owner: Owner,
    signal: OtelSignal,
    records: Vec<OtelRecord>,
    truncated: bool,
) -> Vec<KnownEvent> {
    let event = |records: Vec<OtelRecord>, truncated: bool| {
        KnownEvent::Otel(OtelEvent {
            job: Some(owner.job),
            attempt: Some(owner.attempt),
            lease_epoch: Some(owner.epoch),
            signal,
            records,
            truncated,
        })
    };
    let base = json_len(&event(Vec::new(), true));
    let mut events = Vec::new();
    let mut chunk = Vec::new();
    let mut chunk_cut = truncated;
    let mut used = base;
    for mut record in records {
        let mut length = json_len(&record) + 1;
        let mut cut = false;
        if base + length > EVENT_BUDGET {
            record.attributes.clear();
            record.body = None;
            length = json_len(&record) + 1;
            cut = true;
        }
        if !chunk.is_empty() && used + length > EVENT_BUDGET {
            events.push(event(std::mem::take(&mut chunk), chunk_cut));
            chunk_cut = truncated;
            used = base;
        }
        used += length;
        chunk_cut |= cut;
        chunk.push(record);
    }
    if !chunk.is_empty() {
        events.push(event(chunk, chunk_cut));
    }
    events
}

/// The length of a value serialised as JSON.
fn json_len<T: serde::Serialize>(value: &T) -> usize {
    serde_json::to_string(value).map_or(0, |text| text.len())
}

/// The collector's answer: an empty `Export*ServiceResponse` in the request's format.
fn accepted(format: Format) -> Response {
    let body = match format {
        Format::Protobuf => Vec::new(),
        Format::Json => b"{}".to_vec(),
    };
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, format.media_type())],
        body,
    )
        .into_response()
}

#[cfg(test)]
mod tests;
