//! What colonyctl reads from Claude Code's OpenTelemetry (monitoring page,
//! `docs/validation.md`; ADR 0023).
//!
//! Claude Code logs one `claude_code.api_request` event per API request (its `event.name`
//! attribute is `api_request`), with the request's `model`, `input_tokens`,
//! `output_tokens`, `cache_read_tokens`, `cache_creation_tokens`, `cost_usd`,
//! `duration_ms`, and its `request_id` when the API response carried one. Every event also
//! carries standard attributes: `session.id` (the session id colonyctl chose with
//! `--session-id`), `prompt.id`, and the account as `user.account_uuid`, `user.account_id`,
//! `user.email`, `user.id` and `organization.id`.
//!
//! These events are Claude Code's usage of record: the Anthropic API's input tokens
//! exclude cache reads and writes, so `input_tokens` is `input_uncached`,
//! `cache_read_tokens` is `cache_read` and `cache_creation_tokens` is `cache_write`. A
//! request's id is its `request_id`; without one the record gets the id
//! `<session.id>:<position>` (`requestIdDerived`), which the hub keeps `auxiliary`, and a
//! record with neither reports no usage. The account id is `user.account_uuid`, which the
//! node turns into an HMAC; the account attributes never leave the node.

use colonyctl_protocol::Timestamp;
use colonyctl_protocol::ids::SessionId;
use colonyctl_protocol::node::OtelSignal;
use colonyctl_protocol::usage::{TokenCounts, UsageRecord, UsageSource};
use serde_json::{Map, Value};

use crate::telemetry::{TelemetryMapper, TelemetryMapping, TelemetryRecord, is_personal_attribute};

/// The attributes of Claude Code's telemetry that may leave the node (monitoring page,
/// checked 2026-12-23): event name, time and order, the session and prompt ids, the
/// model, the token counts, cost, durations, the request id and status, the tool name,
/// success, the permission decision, errors, status codes and attempts. Left out: the
/// account and organisation (`user.*`, `organization.id`; personal attributes are never
/// forwarded anyway), the working directories (`workspace.host_paths`), the repository
/// (`vcs.*`), prompts and responses (`prompt`, `response`), tool parameters and input
/// (`tool_parameters`, `tool_input`) and API bodies (`body`), which hold file contents
/// and paths that the raw archive already has.
pub(crate) const ALLOWED_ATTRIBUTES: &[&str] = &[
    "event.name",
    "event.timestamp",
    "event.sequence",
    "session.id",
    "prompt.id",
    "model",
    "input_tokens",
    "output_tokens",
    "cache_read_tokens",
    "cache_creation_tokens",
    "cache_creation_5m_tokens",
    "cache_creation_1h_tokens",
    "cost_usd",
    "cost_usd_micros",
    "duration_ms",
    "ttft_ms",
    "request_id",
    "request_status",
    "tool_name",
    "success",
    "decision",
    "decision_type",
    "decision_source",
    "error",
    "error_type",
    "status_code",
    "attempt",
];

/// The names an API request event goes by: its `event.name` attribute, or the event's
/// full name (the log record's event name, or its body).
const API_REQUEST_NAMES: [&str; 2] = ["api_request", "claude_code.api_request"];

/// The standard attribute that holds the account's UUID.
const ACCOUNT_ATTRIBUTE: &str = "user.account_uuid";

/// Claude Code's telemetry mapper ([`crate::Runtime::telemetry`]).
#[derive(Debug, Clone, Copy, Default)]
pub struct ClaudeTelemetry;

impl TelemetryMapper for ClaudeTelemetry {
    fn keep_attribute(&self, name: &str) -> bool {
        ALLOWED_ATTRIBUTES.contains(&name)
    }

    fn maps_usage(&self) -> bool {
        true
    }

    fn map(&self, record: &TelemetryRecord, position: u64) -> TelemetryMapping {
        TelemetryMapping {
            usage: usage_record(record, position),
            account_id: record.string(ACCOUNT_ATTRIBUTE).map(str::to_owned),
        }
    }
}

/// Whether a record is a `claude_code.api_request` event.
fn is_api_request(record: &TelemetryRecord) -> bool {
    record.signal == OtelSignal::Logs
        && (API_REQUEST_NAMES.contains(&record.name.as_str())
            || record
                .body
                .as_ref()
                .and_then(Value::as_str)
                .is_some_and(|body| API_REQUEST_NAMES.contains(&body)))
}

/// The usage of the API request a record reports, if it is one.
pub(crate) fn usage_record(record: &TelemetryRecord, position: u64) -> Option<UsageRecord> {
    if !is_api_request(record) {
        return None;
    }
    let input = record.count("input_tokens")?;
    let output = record.count("output_tokens")?;
    let session = record.string("session.id");
    let (request_id, derived) = match record.string("request_id") {
        Some(id) => (id.to_owned(), false),
        None => (format!("{}:{position}", session?), true),
    };
    let cache_write = record.count("cache_creation_tokens").or_else(|| {
        let five = record.count("cache_creation_5m_tokens");
        let hour = record.count("cache_creation_1h_tokens");
        (five.is_some() || hour.is_some())
            .then(|| five.unwrap_or(0).saturating_add(hour.unwrap_or(0)))
    });
    // The kept attributes, as received.
    let raw: Map<String, Value> = record
        .attributes
        .iter()
        .filter(|(name, _)| ALLOWED_ATTRIBUTES.contains(&name.as_str()))
        .filter(|(name, _)| !is_personal_attribute(name))
        .map(|(name, value)| (name.clone(), value.clone()))
        .collect();
    let at = record.time.or_else(|| {
        record
            .string("event.timestamp")
            .and_then(|text| Timestamp::parse_rfc3339(text).ok())
    });
    Some(UsageRecord {
        source: UsageSource::Otel,
        request_id,
        session_id: session.map(SessionId::new),
        turn_id: None,
        at,
        model_requested: None,
        model_served: record.string("model").map(str::to_owned),
        tokens: TokenCounts {
            input_uncached: input,
            cache_read: record.count("cache_read_tokens").unwrap_or(0),
            cache_write: cache_write.unwrap_or(0),
            output,
            reasoning: None,
        },
        raw_usage_json: Value::Object(raw),
        request_id_derived: derived,
    })
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    const SESSION: &str = "3b2f6c1e-8d4a-5f7b-9c0e-1a2b3c4d5e6f";

    fn record(name: &str, attributes: Value) -> TelemetryRecord {
        TelemetryRecord {
            attributes: attributes.as_object().cloned().unwrap_or_default(),
            resource: json!({ "service.name": "claude-code", "colonyctl.job_id": "12" })
                .as_object()
                .cloned()
                .unwrap_or_default(),
            ..TelemetryRecord::new(OtelSignal::Logs, name)
        }
    }

    fn request(request_id: Option<&str>) -> TelemetryRecord {
        let mut attributes = json!({
            "event.name": "api_request",
            "event.timestamp": "2026-12-23T10:00:00.000Z",
            "event.sequence": 4,
            "session.id": SESSION,
            "prompt.id": "p-1",
            "user.account_uuid": "0f0e0d0c-0b0a-4909-8807-060504030201",
            "user.account_id": "user_01fake",
            "user.email": "user@example.test",
            "user.id": "anon-1",
            "organization.id": "org-fake",
            "workspace.host_paths": ["/home/me/project"],
            "model": "claude-fable-5-2",
            "input_tokens": 1200,
            "output_tokens": 300,
            "cache_read_tokens": 5000,
            "cache_creation_tokens": 800,
            "cost_usd": 0.01,
            "duration_ms": 500,
        });
        if let Some(id) = request_id {
            attributes["request_id"] = json!(id);
        }
        record("api_request", attributes)
    }

    /// An API request with the vendor's request id becomes a usage record keyed by it;
    /// Anthropic's input tokens exclude the cache.
    #[test]
    fn an_api_request_is_a_usage_record() {
        let mapping = ClaudeTelemetry.map(&request(Some("req_011abc")), 3);
        let usage = mapping.usage.unwrap_or_else(|| panic!("no usage"));
        assert_eq!(usage.source, UsageSource::Otel);
        assert_eq!(usage.request_id, "req_011abc");
        assert!(!usage.request_id_derived);
        assert_eq!(usage.session_id, Some(SessionId::new(SESSION)));
        assert_eq!(usage.model_served.as_deref(), Some("claude-fable-5-2"));
        assert_eq!(usage.model_requested, None);
        assert_eq!(
            usage.tokens,
            TokenCounts {
                input_uncached: 1200,
                cache_read: 5000,
                cache_write: 800,
                output: 300,
                reasoning: None,
            }
        );
        assert!(usage.at.is_some());
        // The raw usage is the kept attributes: no account, no paths.
        let raw = usage.raw_usage_json.to_string();
        for absent in ["user.", "organization", "workspace.host_paths", "/home/me"] {
            assert!(!raw.contains(absent), "{absent} in {raw}");
        }
        assert_eq!(usage.raw_usage_json["request_id"], "req_011abc");
        assert_eq!(usage.raw_usage_json["cache_creation_tokens"], 800);
        assert_eq!(
            mapping.account_id.as_deref(),
            Some("0f0e0d0c-0b0a-4909-8807-060504030201")
        );
    }

    /// Without a request id the id is derived from the session and the position; without a
    /// session either, the record reports no usage.
    #[test]
    fn a_request_without_an_id_gets_a_derived_one() {
        let usage = usage_record(&request(None), 2).unwrap_or_else(|| panic!("no usage"));
        assert_eq!(usage.request_id, format!("{SESSION}:2"));
        assert!(usage.request_id_derived);

        let mut anonymous = request(None);
        anonymous.attributes.remove("session.id");
        assert!(usage_record(&anonymous, 2).is_none());
        let mut anonymous_with_id = request(Some("req_1"));
        anonymous_with_id.attributes.remove("session.id");
        let usage = usage_record(&anonymous_with_id, 1).unwrap_or_else(|| panic!("no usage"));
        assert_eq!(usage.session_id, None);
    }

    /// Counts sent as text are read; missing cache counts are zero, and the cache write
    /// split by lifetime adds up when the total is missing.
    #[test]
    fn counts_are_read_leniently() {
        let mut text = request(Some("req_1"));
        text.attributes.insert("input_tokens".into(), json!("42"));
        text.attributes.remove("cache_read_tokens");
        text.attributes.remove("cache_creation_tokens");
        let usage = usage_record(&text, 1).unwrap_or_else(|| panic!("no usage"));
        assert_eq!(usage.tokens.input_uncached, 42);
        assert_eq!(usage.tokens.cache_read, 0);
        assert_eq!(usage.tokens.cache_write, 0);
        text.attributes
            .insert("cache_creation_5m_tokens".into(), json!(30));
        text.attributes
            .insert("cache_creation_1h_tokens".into(), json!(12));
        let usage = usage_record(&text, 1).unwrap_or_else(|| panic!("no usage"));
        assert_eq!(usage.tokens.cache_write, 42);
        text.attributes.remove("output_tokens");
        assert!(usage_record(&text, 1).is_none());
    }

    /// The event is recognised by its `event.name`, its full name or its body; other events
    /// and metrics report no usage, but may name the account.
    #[test]
    fn only_api_requests_are_usage() {
        let mut full_name = request(Some("req_1"));
        full_name.attributes.remove("event.name");
        full_name.name = "claude_code.api_request".into();
        assert!(usage_record(&full_name, 1).is_some());
        let mut by_body = request(Some("req_1"));
        by_body.name = String::new();
        by_body.body = Some(json!("claude_code.api_request"));
        assert!(usage_record(&by_body, 1).is_some());

        let mut metric = request(Some("req_1"));
        metric.signal = OtelSignal::Metrics;
        assert!(usage_record(&metric, 1).is_none());

        let tool = record(
            "tool_result",
            json!({ "event.name": "tool_result", "session.id": SESSION, "tool_name": "Bash",
                    "input_tokens": 1, "output_tokens": 1,
                    "user.account_uuid": "0f0e0d0c-0b0a-4909-8807-060504030201" }),
        );
        let mapping = ClaudeTelemetry.map(&tool, 1);
        assert!(mapping.usage.is_none());
        assert!(mapping.account_id.is_some());
    }

    #[test]
    fn the_account_paths_and_content_are_not_kept() {
        for name in [
            "user.account_uuid",
            "user.account_id",
            "user.email",
            "user.id",
            "organization.id",
            "workspace.host_paths",
            "vcs.repository.url.full",
            "prompt",
            "response",
            "tool_parameters",
            "tool_input",
            "body",
            "service.name",
        ] {
            assert!(!ClaudeTelemetry.keep_attribute(name), "{name}");
        }
        for name in [
            "event.name",
            "session.id",
            "prompt.id",
            "model",
            "input_tokens",
            "cache_creation_tokens",
            "cost_usd",
            "request_id",
            "tool_name",
            "decision",
            "status_code",
        ] {
            assert!(ClaudeTelemetry.keep_attribute(name), "{name}");
        }
        assert!(ALLOWED_ATTRIBUTES.iter().all(|a| !is_personal_attribute(a)));
        assert!(!ClaudeTelemetry.keep_body(&request(None)));
        assert!(ClaudeTelemetry.maps_usage());
    }
}
