//! The receiver over real HTTP on `127.0.0.1`, with Codex's mapper.

use colonyctl_protocol::ids::BootId;
use colonyctl_runtimes::codex::CodexTelemetry;
use opentelemetry_proto::tonic::collector::logs::v1::ExportLogsServiceRequest;
use opentelemetry_proto::tonic::collector::metrics::v1::ExportMetricsServiceRequest;
use opentelemetry_proto::tonic::common::v1::{AnyValue, KeyValue, any_value};
use opentelemetry_proto::tonic::logs::v1::{LogRecord, ResourceLogs, ScopeLogs};
use opentelemetry_proto::tonic::metrics::v1::{
    Gauge, Metric, NumberDataPoint, ResourceMetrics, ScopeMetrics, metric, number_data_point,
};
use opentelemetry_proto::tonic::resource::v1::Resource;
use prost::Message as _;
use serde_json::json;

use super::*;
use crate::store::OutboxLimits;

const ACCOUNT: &str = "account-1234";
const EMAIL: &str = "user@example.test";
const SECRET: &str = "s3cr3t-token-value";

struct Harness {
    receiver: Arc<Receiver>,
    store: Arc<Store>,
    events: EventQueue,
    key: Arc<RwLock<Option<AccountHmacKey>>>,
    dir: JobDir,
    http: reqwest::Client,
    _temp: tempfile::TempDir,
}

impl Harness {
    async fn start() -> Self {
        Self::start_with(MAX_ARCHIVE_BYTES).await
    }

    /// A receiver whose archives grow to at most `archive_limit` bytes.
    async fn start_with(archive_limit: u64) -> Self {
        let temp = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let dir = JobDir::new(temp.path().join("1-1-7"));
        dir.create().unwrap_or_else(|e| panic!("{e}"));
        let conn = crate::db::open_in_memory().unwrap_or_else(|e| panic!("{e}"));
        let redactor = Redactor::default();
        redactor.add(SECRET);
        let store = Arc::new(
            Store::open(
                conn,
                BootId::new("boot-1"),
                redactor,
                OutboxLimits::default(),
            )
            .unwrap_or_else(|e| panic!("{e}")),
        );
        let (events, _writer) = EventQueue::start(store.clone());
        let key = Arc::new(RwLock::new(Some(AccountHmacKey::from_bytes([7; 32]))));
        let receiver =
            Receiver::start_with(events.clone(), store.clone(), key.clone(), archive_limit)
                .await
                .unwrap_or_else(|e| panic!("{e}"));
        Self {
            receiver,
            store,
            events,
            key,
            dir,
            http: reqwest::Client::new(),
            _temp: temp,
        }
    }

    fn register(&self, mapper: Option<Arc<dyn TelemetryMapper>>) -> Registration {
        let owner = Owner {
            job: JobId::new(1),
            attempt: AttemptNo::FIRST,
            epoch: LeaseEpoch::new(7),
        };
        self.receiver.register(owner, &self.dir, mapper)
    }

    fn codex(&self) -> Registration {
        self.register(Some(Arc::new(CodexTelemetry)))
    }

    async fn post(
        &self,
        url: &str,
        content_type: &str,
        gzip: bool,
        body: Vec<u8>,
    ) -> (StatusCode, Option<String>, Vec<u8>) {
        let mut request = self
            .http
            .post(url)
            .header(header::CONTENT_TYPE, content_type);
        if gzip {
            request = request.header(header::CONTENT_ENCODING, "gzip");
        }
        let response = request
            .body(body)
            .send()
            .await
            .unwrap_or_else(|e| panic!("{e}"));
        let status = StatusCode::from_u16(response.status().as_u16())
            .unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        let content_type = response
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned);
        let bytes = response.bytes().await.unwrap_or_default().to_vec();
        (status, content_type, bytes)
    }

    /// Every committed event, in sequence order.
    async fn events(&self) -> Vec<Value> {
        self.events.flush().await;
        self.store
            .with_conn(|conn| {
                let mut select = conn.prepare("SELECT event_json FROM outbox ORDER BY seq")?;
                select
                    .query_map([], |row| row.get::<_, String>(0))?
                    .collect::<rusqlite::Result<Vec<_>>>()
            })
            .unwrap_or_default()
            .iter()
            .filter_map(|json| serde_json::from_str(json).ok())
            .collect()
    }

    fn archive(&self) -> Vec<u8> {
        std::fs::read(self.dir.telemetry_dir().join(ARCHIVE_FILE_NAME)).unwrap_or_default()
    }
}

fn of_kind<'a>(events: &'a [Value], kind: &str) -> Vec<&'a Value> {
    events.iter().filter(|e| e["kind"] == kind).collect()
}

fn kv(key: &str, value: any_value::Value) -> KeyValue {
    KeyValue {
        key: key.to_owned(),
        value: Some(AnyValue { value: Some(value) }),
        ..KeyValue::default()
    }
}

fn text(key: &str, value: &str) -> KeyValue {
    kv(key, any_value::Value::StringValue(value.to_owned()))
}

fn int(key: &str, value: i64) -> KeyValue {
    kv(key, any_value::Value::IntValue(value))
}

/// A Codex `codex.sse_event` record of a completed response.
fn response(input: i64, cached: i64, output: i64) -> LogRecord {
    LogRecord {
        time_unix_nano: 1_798_000_000_000_000_000,
        attributes: vec![
            text("event.name", "codex.sse_event"),
            text("event.kind", "response.completed"),
            text("conversation.id", "thr_1"),
            text("model", "gpt-6.2-sol"),
            text("user.account_id", ACCOUNT),
            text("user.email", EMAIL),
            int("input_token_count", input),
            int("cached_token_count", cached),
            int("output_token_count", output),
            int("reasoning_token_count", 0),
        ],
        ..LogRecord::default()
    }
}

fn logs(records: Vec<LogRecord>) -> ExportLogsServiceRequest {
    ExportLogsServiceRequest {
        resource_logs: vec![ResourceLogs {
            resource: Some(Resource {
                attributes: vec![
                    text("service.name", "codex_cli_rs"),
                    text("colonyctl.job_id", "1"),
                ],
                ..Resource::default()
            }),
            scope_logs: vec![ScopeLogs {
                log_records: records,
                ..ScopeLogs::default()
            }],
            ..ResourceLogs::default()
        }],
    }
}

fn gzip(bytes: &[u8]) -> Vec<u8> {
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    encoder.write_all(bytes).unwrap_or_else(|e| panic!("{e}"));
    encoder.finish().unwrap_or_else(|e| panic!("{e}"))
}

/// Parses the archive: `(header, body)` per request.
fn archived(bytes: &[u8]) -> Vec<(Value, Vec<u8>)> {
    let mut records = Vec::new();
    let mut rest = bytes;
    let take = |rest: &mut &[u8]| {
        let (len, tail) = rest.split_at(4);
        let len = u32::from_be_bytes(len.try_into().unwrap_or_default()) as usize;
        let (data, tail) = tail.split_at(len);
        *rest = tail;
        data.to_vec()
    };
    while !rest.is_empty() {
        let header = take(&mut rest);
        let body = take(&mut rest);
        records.push((serde_json::from_slice(&header).unwrap_or(Value::Null), body));
    }
    records
}

fn contains(haystack: &[u8], needle: &str) -> bool {
    haystack
        .windows(needle.len())
        .any(|window| window == needle.as_bytes())
}

/// A protobuf export answers like a collector; its records become an `otel` event
/// without the account or the e-mail address, usage events with derived ids, and, once
/// the endpoint closes, one `session_info` with the account's HMAC.
#[tokio::test]
async fn protobuf_logs_become_events_without_personal_attributes() {
    let h = Harness::start().await;
    let registration = h.codex();
    registration
        .session_link()
        .set(SessionId::new("thr_1"))
        .await;
    let base = registration.endpoint().base_url;
    let request = logs(vec![
        response(2, 0, 0),
        response(1000, 200, 50),
        response(1000, 300, 30),
    ]);
    let (status, content_type, body) = h
        .post(
            &format!("{base}/v1/logs"),
            "application/x-protobuf",
            false,
            request.encode_to_vec(),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(content_type.as_deref(), Some("application/x-protobuf"));
    assert!(body.is_empty(), "an empty ExportLogsServiceResponse");

    let events = h.events().await;
    let otel = of_kind(&events, "otel");
    assert_eq!(otel.len(), 1);
    assert_eq!(otel[0]["signal"], "logs");
    assert_eq!(otel[0]["job"], 1);
    assert_eq!(otel[0]["leaseEpoch"], 7);
    let records = otel[0]["records"].as_array().cloned().unwrap_or_default();
    assert_eq!(records.len(), 3);
    assert_eq!(records[1]["name"], "codex.sse_event");
    assert_eq!(records[1]["attributes"]["conversation.id"], "thr_1");
    assert_eq!(records[1]["attributes"]["input_token_count"], 1000);
    assert!(records[1]["time"].is_string());
    let text = serde_json::to_string(&events).unwrap_or_default();
    assert!(!text.contains(EMAIL) && !text.contains(ACCOUNT), "{text}");
    assert!(!text.contains("service.name"), "not on Codex's allow-list");

    let usage = of_kind(&events, "usage");
    let ids: Vec<&str> = usage
        .iter()
        .filter_map(|u| u["record"]["requestId"].as_str())
        .collect();
    assert_eq!(ids, ["thr_1:1", "thr_1:2", "thr_1:3"]);
    assert_eq!(usage[1]["record"]["source"], "otel");
    assert_eq!(usage[1]["record"]["requestIdDerived"], true);
    assert_eq!(usage[1]["record"]["inputUncached"], 800);
    assert_eq!(usage[1]["record"]["cacheRead"], 200);
    assert_eq!(usage[2]["record"]["output"], 30);

    assert!(
        of_kind(&events, "session_info").is_empty(),
        "not before the close"
    );

    // Positions go on in a second request.
    let (status, _, _) = h
        .post(
            &format!("{base}/v1/logs"),
            "application/x-protobuf",
            false,
            logs(vec![response(5, 0, 1)]).encode_to_vec(),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let events = h.events().await;
    assert_eq!(
        of_kind(&events, "usage")
            .last()
            .map(|u| u["record"]["requestId"].clone()),
        Some(json!("thr_1:4"))
    );

    registration.retire_after(Duration::ZERO).await;
    let events = h.events().await;
    let info = of_kind(&events, "session_info");
    assert_eq!(info.len(), 1, "sent once");
    let expected = AccountHmacKey::from_bytes([7; 32])
        .account_hmac(ACCOUNT)
        .unwrap_or_default();
    assert_eq!(info[0]["accountHmac"], expected.as_str());
    assert_eq!(info[0]["sessionId"], "thr_1");
}

/// JSON is tolerated, gzip is decompressed, and both are archived decompressed with what
/// they were.
#[tokio::test]
async fn json_and_gzip_are_accepted_and_archived() {
    let h = Harness::start().await;
    let registration = h.codex();
    let base = registration.endpoint().base_url;
    let request = logs(vec![response(10, 0, 1)]);
    let json_body = serde_json::to_vec(&request).unwrap_or_default();
    let (status, content_type, body) = h
        .post(
            &format!("{base}/v1/logs"),
            "application/json; charset=utf-8",
            false,
            json_body,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(content_type.as_deref(), Some("application/json"));
    assert_eq!(body, b"{}");

    let metric = ExportMetricsServiceRequest {
        resource_metrics: vec![ResourceMetrics {
            scope_metrics: vec![ScopeMetrics {
                metrics: vec![Metric {
                    name: "codex.turns".into(),
                    data: Some(metric::Data::Gauge(Gauge {
                        data_points: vec![NumberDataPoint {
                            value: Some(number_data_point::Value::AsInt(3)),
                            attributes: vec![
                                text("model", "gpt-6.2-sol"),
                                text("user.email", EMAIL),
                            ],
                            ..NumberDataPoint::default()
                        }],
                    })),
                    ..Metric::default()
                }],
                ..ScopeMetrics::default()
            }],
            ..ResourceMetrics::default()
        }],
    };
    let (status, _, _) = h
        .post(
            &format!("{base}/v1/metrics"),
            "application/x-protobuf",
            true,
            gzip(&metric.encode_to_vec()),
        )
        .await;
    assert_eq!(status, StatusCode::OK);

    let events = h.events().await;
    let otel = of_kind(&events, "otel");
    assert_eq!(otel.len(), 2);
    assert_eq!(otel[1]["signal"], "metrics");
    assert_eq!(otel[1]["records"][0]["name"], "codex.turns");
    assert_eq!(otel[1]["records"][0]["value"], 3);
    assert_eq!(
        otel[1]["records"][0]["attributes"],
        json!({ "model": "gpt-6.2-sol" })
    );
    assert_eq!(of_kind(&events, "usage").len(), 1);

    let archive = archived(&h.archive());
    assert_eq!(archive.len(), 2);
    assert_eq!(archive[0].0["signal"], "logs");
    assert_eq!(archive[0].0["contentType"], "application/json");
    assert_eq!(archive[0].0["gzip"], false);
    assert!(archive[0].0["receivedAt"].is_string());
    assert_eq!(archive[1].0["signal"], "metrics");
    assert_eq!(archive[1].0["gzip"], true);
    // Stored decompressed, so it still decodes (the masked e-mail address has its length).
    let decoded = ExportMetricsServiceRequest::decode(&archive[1].1[..]);
    assert!(decoded.is_ok(), "{decoded:?}");
}

#[tokio::test]
async fn unknown_tokens_and_signals_get_404() {
    let h = Harness::start().await;
    let registration = h.codex();
    let base = registration.endpoint().base_url;
    let body = logs(vec![response(1, 0, 1)]).encode_to_vec();
    let other = format!(
        "http://{}/otlp/{}/v1/logs",
        h.receiver.addr(),
        "0".repeat(64)
    );
    let (status, _, _) = h
        .post(&other, "application/x-protobuf", false, body.clone())
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _, _) = h
        .post(
            &format!("{base}/v1/profiles"),
            "application/x-protobuf",
            false,
            body.clone(),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _, _) = h
        .post(
            &format!("{base}/v1/logs"),
            "text/plain",
            false,
            body.clone(),
        )
        .await;
    assert_eq!(status, StatusCode::UNSUPPORTED_MEDIA_TYPE);
    let (status, _, _) = h
        .post(
            &format!("{base}/v1/logs"),
            "application/x-protobuf",
            false,
            b"\xff\xff not protobuf".to_vec(),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    // A closed endpoint is unknown too.
    drop(registration);
    let (status, _, _) = h
        .post(
            &format!("{base}/v1/logs"),
            "application/x-protobuf",
            false,
            body,
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert!(of_kind(&h.events().await, "otel").is_empty());
}

/// Bodies above 4 MiB are refused, also when only their decompressed form is.
#[tokio::test]
async fn large_bodies_are_refused() {
    let h = Harness::start().await;
    let registration = h.codex();
    let url = format!("{}/v1/logs", registration.endpoint().base_url);
    let big = vec![0u8; MAX_REQUEST_BYTES + 1];
    let (status, _, _) = h
        .post(&url, "application/x-protobuf", false, big.clone())
        .await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
    let bomb = gzip(&big);
    assert!(bomb.len() < 64 * 1024);
    let (status, _, _) = h.post(&url, "application/x-protobuf", true, bomb).await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
    let (status, _, _) = h
        .post(&url, "application/x-protobuf", true, b"not gzip".to_vec())
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

/// A mapper that allows every attribute and body.
#[derive(Debug)]
struct Everything;

impl TelemetryMapper for Everything {
    fn keep_attribute(&self, _name: &str) -> bool {
        true
    }

    fn keep_body(&self, _record: &TelemetryRecord) -> bool {
        true
    }

    fn map(
        &self,
        _record: &TelemetryRecord,
        _position: u64,
    ) -> colonyctl_runtimes::TelemetryMapping {
        colonyctl_runtimes::TelemetryMapping::default()
    }
}

/// Personal attributes never leave the node, whatever the mapper allows; known secrets
/// are masked in the events and in the archive, personal values in the archive; without
/// a mapper nothing but names, times and values is forwarded.
#[tokio::test]
async fn personal_attributes_and_secrets_never_leave_the_node() {
    let h = Harness::start().await;
    let registration = h.register(Some(Arc::new(Everything)));
    let mut record = response(1, 0, 1);
    record.attributes.extend([
        text("user.id", "user-5678"),
        text("organization.id", "org-9012"),
        text("enduser.id", "person-3456"),
        text("error.message", &format!("bad token {SECRET}")),
    ]);
    record.body = Some(AnyValue {
        value: Some(any_value::Value::StringValue("short body".into())),
    });
    let mut request = logs(vec![record.clone()]);
    request.resource_logs[0]
        .resource
        .get_or_insert_with(Resource::default)
        .attributes
        .push(text("user.account_uuid", "uuid-7890"));
    let (status, _, _) = h
        .post(
            &format!("{}/v1/logs", registration.endpoint().base_url),
            "application/x-protobuf",
            false,
            request.encode_to_vec(),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let events = h.events().await;
    let text_of_events = serde_json::to_string(&events).unwrap_or_default();
    for value in [
        ACCOUNT,
        EMAIL,
        "user-5678",
        "org-9012",
        "person-3456",
        "uuid-7890",
        SECRET,
    ] {
        assert!(
            !text_of_events.contains(value),
            "{value} in {text_of_events}"
        );
    }
    let otel = of_kind(&events, "otel");
    let attributes = &otel[0]["records"][0]["attributes"];
    assert_eq!(
        attributes["service.name"], "codex_cli_rs",
        "the resource's, allowed"
    );
    assert_eq!(
        attributes["error.message"],
        format!("bad token {}", "*".repeat(SECRET.len()))
    );
    assert_eq!(otel[0]["records"][0]["body"], "short body");

    let archive = h.archive();
    for value in [
        ACCOUNT,
        EMAIL,
        "user-5678",
        "org-9012",
        "person-3456",
        "uuid-7890",
        SECRET,
    ] {
        assert!(!contains(&archive, value), "{value} in the archive");
    }
    assert!(contains(&archive, "thr_1"), "the rest is kept");
    let body = &archived(&archive)[0].1;
    assert!(ExportLogsServiceRequest::decode(&body[..]).is_ok());

    // Without a mapper: no attributes, no body, no usage.
    drop(registration);
    let bare = h.register(None);
    let (status, _, _) = h
        .post(
            &format!("{}/v1/logs", bare.endpoint().base_url),
            "application/x-protobuf",
            false,
            logs(vec![record]).encode_to_vec(),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let events = h.events().await;
    let last = of_kind(&events, "otel")
        .last()
        .map(|e| e["records"][0].clone());
    let last = last.unwrap_or_default();
    assert_eq!(last["name"], "codex.sse_event");
    assert_eq!(last["attributes"], json!({}));
    assert!(last["body"].is_null());
    assert_eq!(of_kind(&events, "usage").len(), 0);
}

/// A request larger than one event is split; long strings are cut and marked.
#[tokio::test]
async fn large_requests_are_split_and_long_strings_cut() {
    let h = Harness::start().await;
    let registration = h.codex();
    let long = "e".repeat(3 * 1024);
    let mut records: Vec<LogRecord> = (0..200)
        .map(|_| LogRecord {
            attributes: vec![
                text("event.name", "codex.api_request"),
                text("error.message", &long),
            ],
            ..LogRecord::default()
        })
        .collect();
    records.push(LogRecord {
        attributes: vec![text("error.message", &"x".repeat(10 * 1024))],
        ..LogRecord::default()
    });
    let (status, _, _) = h
        .post(
            &format!("{}/v1/logs", registration.endpoint().base_url),
            "application/x-protobuf",
            false,
            logs(records).encode_to_vec(),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let events = h.events().await;
    let otel = of_kind(&events, "otel");
    assert!(otel.len() >= 3, "{} events", otel.len());
    let total: usize = otel
        .iter()
        .map(|e| e["records"].as_array().map_or(0, Vec::len))
        .sum();
    assert_eq!(total, 201);
    for event in &otel {
        assert!(event.to_string().len() + ENVELOPE_OVERHEAD <= MAX_EVENT_BYTES);
        assert_eq!(event["truncated"], true, "the request had a cut string");
    }
    let last = otel
        .last()
        .map(|e| e["records"].as_array().cloned().unwrap_or_default());
    let cut = last.unwrap_or_default().last().cloned().unwrap_or_default();
    assert_eq!(
        cut["attributes"]["error.message"].as_str().map(str::len),
        Some(MAX_ATTRIBUTE_BYTES)
    );
}

/// An account id seen before the hub's key arrived is sent when the endpoint closes.
#[tokio::test]
async fn an_account_seen_before_the_key_is_sent_later() {
    let h = Harness::start().await;
    *h.key.write().unwrap_or_else(PoisonError::into_inner) = None;
    let registration = h.codex();
    let (status, _, _) = h
        .post(
            &format!("{}/v1/logs", registration.endpoint().base_url),
            "application/x-protobuf",
            false,
            logs(vec![response(1, 0, 1)]).encode_to_vec(),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert!(of_kind(&h.events().await, "session_info").is_empty());
    *h.key.write().unwrap_or_else(PoisonError::into_inner) =
        Some(AccountHmacKey::from_bytes([7; 32]));
    registration.retire_after(Duration::ZERO).await;
    let events = h.events().await;
    assert_eq!(of_kind(&events, "session_info").len(), 1);
    let summary = of_kind(&events, "usage_summary");
    assert_eq!(summary.len(), 1);
    assert_eq!(summary[0]["source"], "otel");
    assert_eq!(summary[0]["records"], 1);
    assert_eq!(summary[0]["dropped"], 0);
}

/// The account HMAC goes when the endpoint closes, once every record arrived: with the
/// attempt's session id when the node learnt it meanwhile, without one otherwise.
#[tokio::test]
async fn the_account_is_sent_when_the_endpoint_closes() {
    let h = Harness::start().await;
    let registration = h.codex();
    let url = format!("{}/v1/logs", registration.endpoint().base_url);
    let body = logs(vec![response(1, 0, 1)]).encode_to_vec();
    let (status, _, _) = h
        .post(&url, "application/x-protobuf", false, body.clone())
        .await;
    assert_eq!(status, StatusCode::OK);
    registration
        .session_link()
        .set(SessionId::new("thr_1"))
        .await;
    assert!(of_kind(&h.events().await, "session_info").is_empty());
    registration.retire_after(Duration::ZERO).await;
    let events = h.events().await;
    let info = of_kind(&events, "session_info");
    assert_eq!(info.len(), 1);
    assert_eq!(info[0]["sessionId"], "thr_1");
    assert!(info[0]["accountHmac"].is_string());

    // Without a session id.
    let other = h.codex();
    let (status, _, _) = h
        .post(
            &format!("{}/v1/logs", other.endpoint().base_url),
            "application/x-protobuf",
            false,
            body,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    other.retire_after(Duration::ZERO).await;
    let events = h.events().await;
    let info = of_kind(&events, "session_info");
    assert_eq!(info.len(), 2);
    assert!(info[1]["sessionId"].is_null(), "{}", info[1]);
}

/// Records that name different account ids, for example because another local user who
/// read the endpoint sent some, give no account HMAC but a notice; the records still
/// become events.
#[tokio::test]
async fn different_account_ids_give_no_account() {
    let h = Harness::start().await;
    let registration = h.codex();
    registration
        .session_link()
        .set(SessionId::new("thr_1"))
        .await;
    let url = format!("{}/v1/logs", registration.endpoint().base_url);
    let mut forged = response(5, 0, 5);
    for attribute in &mut forged.attributes {
        if attribute.key == "user.account_id" {
            *attribute = text("user.account_id", "account-forged");
        }
    }
    for records in [vec![forged], vec![response(1, 0, 1)]] {
        let (status, _, _) = h
            .post(
                &url,
                "application/x-protobuf",
                false,
                logs(records).encode_to_vec(),
            )
            .await;
        assert_eq!(status, StatusCode::OK);
    }
    registration.retire_after(Duration::ZERO).await;
    let events = h.events().await;
    assert!(of_kind(&events, "session_info").is_empty(), "{events:?}");
    let notices: Vec<&Value> = of_kind(&events, "notice")
        .into_iter()
        .filter(|n| n["code"] == "telemetry_accounts_differ")
        .collect();
    assert_eq!(notices.len(), 1, "{events:?}");
    assert_eq!(notices[0]["job"], 1);
    assert_eq!(of_kind(&events, "usage").len(), 2);
    let text = serde_json::to_string(&events).unwrap_or_default();
    assert!(
        !text.contains("account-forged") && !text.contains(ACCOUNT),
        "{text}"
    );
}

/// The archive stops growing at its limit, with one notice; later requests still become
/// events.
#[tokio::test]
async fn the_archive_stops_growing_at_its_limit() {
    let one = logs(vec![response(1, 0, 1)]).encode_to_vec();
    // Room for two requests and their record headers, not for three.
    let limit = (one.len() as u64 + 200) * 2;
    let h = Harness::start_with(limit).await;
    let registration = h.codex();
    let url = format!("{}/v1/logs", registration.endpoint().base_url);
    for _ in 0..4 {
        let (status, _, _) = h
            .post(&url, "application/x-protobuf", false, one.clone())
            .await;
        assert_eq!(status, StatusCode::OK);
    }
    let archive = h.archive();
    assert_eq!(archived(&archive).len(), 2);
    assert!(archive.len() as u64 <= limit);
    let events = h.events().await;
    assert_eq!(of_kind(&events, "otel").len(), 4);
    assert_eq!(of_kind(&events, "usage").len(), 4);
    let notices: Vec<&Value> = of_kind(&events, "notice")
        .into_iter()
        .filter(|n| n["code"] == "telemetry_archive_full")
        .collect();
    assert_eq!(notices.len(), 1, "{events:?}");
    assert_eq!(notices[0]["level"], "warning");
    assert_eq!(MAX_ARCHIVE_BYTES, 256 * 1024 * 1024);
}

/// An exporter that got no answer in time sends its batch again: the request counts once,
/// as the hub stores it once and waits for as many rows as the summary reports.
#[tokio::test]
async fn a_batch_sent_twice_counts_its_requests_once() {
    let h = Harness::start().await;
    let registration = h.register(Some(Arc::new(colonyctl_runtimes::claude::ClaudeTelemetry)));
    let attribute = |key: &str, value: Value| json!({ "key": key, "value": value });
    let batch = json!({"resourceLogs": [{"scopeLogs": [{"logRecords": [{
        "body": {"stringValue": "claude_code.api_request"},
        "attributes": [
            attribute("event.name", json!({"stringValue": "api_request"})),
            attribute("session.id", json!({"stringValue": "s"})),
            attribute("request_id", json!({"stringValue": "req_1"})),
            attribute("input_tokens", json!({"intValue": "3"})),
            attribute("output_tokens", json!({"intValue": "2"})),
        ]
    }]}]}]})
    .to_string();
    for _ in 0..2 {
        let (status, _, _) = h
            .post(
                &format!("{}/v1/logs", registration.endpoint().base_url),
                "application/json",
                false,
                batch.clone().into_bytes(),
            )
            .await;
        assert_eq!(status, StatusCode::OK);
    }
    registration.retire_after(Duration::ZERO).await;
    let events = h.events().await;
    assert_eq!(of_kind(&events, "usage").len(), 1, "{events:?}");
    assert_eq!(of_kind(&events, "usage_summary")[0]["records"], 1);
}

/// The endpoint stays open for 10 seconds after the attempt ended, then closes and
/// reports the telemetry source complete.
#[tokio::test(start_paused = true)]
async fn the_endpoint_closes_ten_seconds_after_the_attempt() {
    assert_eq!(RETIRE_DELAY, Duration::from_secs(10));
    let h = Harness::start().await;
    let registration = h.codex();
    let token = registration.token.clone();
    let retiring = tokio::spawn(registration.retire_after(RETIRE_DELAY));
    tokio::time::sleep(Duration::from_millis(9_900)).await;
    assert!(
        h.receiver.shared.endpoints().contains_key(&token),
        "still open"
    );
    let waiting = {
        let receiver = h.receiver.clone();
        tokio::spawn(async move { receiver.wait_closed(LeaseEpoch::new(7)).await })
    };
    tokio::time::sleep(Duration::from_millis(200)).await;
    retiring.await.unwrap_or_else(|e| panic!("{e}"));
    waiting.await.unwrap_or_else(|e| panic!("{e}"));
    assert!(!h.receiver.shared.endpoints().contains_key(&token));
    let events = h.events().await;
    let summary = of_kind(&events, "usage_summary");
    assert_eq!(summary.len(), 1);
    assert_eq!(summary[0]["records"], 0);
    // Without a mapper that maps usage there is no summary.
    h.register(None).retire_after(Duration::ZERO).await;
    assert_eq!(of_kind(&h.events().await, "usage_summary").len(), 1);
}
