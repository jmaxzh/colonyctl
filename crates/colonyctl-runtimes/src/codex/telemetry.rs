//! What colonyctl reads from Codex's OpenTelemetry (spikes S1 and S4,
//! `docs/validation.md`).
//!
//! Codex logs one event per step of its work, with attributes common to all of them:
//! `conversation.id` (the thread id, which is the session id), `app.version`,
//! `auth_mode`, `terminal.type`, `model`, `slug`, and the account as `user.account_id`
//! and `user.email`. A completed response is a `codex.sse_event` record with
//! `event.kind = response.completed` and the response's token counts:
//! `input_token_count` (cached tokens included, as in Codex's own usage),
//! `cached_token_count`, `output_token_count` (reasoning included),
//! `reasoning_token_count` and `tool_token_count`. Spike S4 matched these one by one to the
//! rollout's `token_usage_record`s and found one more, a 2-token background request that
//! the rollout does not have. Telemetry carries no response id.
//!
//! The mapping is lenient, because these names come from what Codex 0.179 sent in the
//! spikes, not from a published schema: any log record with both `input_token_count` and
//! `output_token_count` is a request unless its `event.kind` names another kind, counts may
//! arrive as numbers or as text, and a record without `conversation.id` reports no usage
//! (there is no session to derive its id from). Its usage record gets the id
//! `<conversation id>:<position>` (`requestIdDerived`); the hub keeps Codex telemetry rows
//! as `auxiliary` until they are matched to rollout records (data model §4).

use colonyctl_protocol::Timestamp;
use colonyctl_protocol::ids::SessionId;
use colonyctl_protocol::node::OtelSignal;
use colonyctl_protocol::usage::{TokenCounts, UsageRecord, UsageSource};
use serde_json::{Map, Value};

use crate::telemetry::{TelemetryMapper, TelemetryMapping, TelemetryRecord};

/// The attributes of Codex's telemetry that may leave the node: event names and kinds,
/// the session, versions, models, durations, statuses, token counts, tool names and
/// decisions. Left out: the account (`user.account_id`, `user.email`; personal
/// attributes are never forwarded anyway), prompts (`prompt`; Codex does not log them
/// with `otel.log_user_prompt=false` either) and tool arguments and output (`arguments`,
/// `output`), which hold file contents and command output that the raw archive already
/// has.
pub(crate) const ALLOWED_ATTRIBUTES: &[&str] = &[
    "event.name",
    "event.kind",
    "event.timestamp",
    "conversation.id",
    "app.version",
    "auth_mode",
    "terminal.type",
    "model",
    "slug",
    "provider_name",
    "reasoning_effort",
    "reasoning_summaries",
    "context_window",
    "max_output_tokens",
    "auto_compact_token_limit",
    "approval_policy",
    "sandbox_policy",
    "mcp_servers",
    "active_profile",
    "attempt",
    "duration_ms",
    "http.response.status_code",
    "error.message",
    "input_token_count",
    "output_token_count",
    "cached_token_count",
    "reasoning_token_count",
    "tool_token_count",
    "prompt_length",
    "tool_name",
    "call_id",
    "decision",
    "source",
    "success",
];

/// The attributes that hold a response's token counts, copied into the usage record's
/// `rawUsageJson` as received.
const TOKEN_ATTRIBUTES: [&str; 5] = [
    "input_token_count",
    "cached_token_count",
    "output_token_count",
    "reasoning_token_count",
    "tool_token_count",
];

/// The `event.kind` of a completed response.
const RESPONSE_COMPLETED: &str = "response.completed";

/// Codex's telemetry mapper ([`crate::Runtime::telemetry`]).
#[derive(Debug, Clone, Copy, Default)]
pub struct CodexTelemetry;

impl TelemetryMapper for CodexTelemetry {
    fn keep_attribute(&self, name: &str) -> bool {
        ALLOWED_ATTRIBUTES.contains(&name)
    }

    fn maps_usage(&self) -> bool {
        true
    }

    fn map(&self, record: &TelemetryRecord, position: u64) -> TelemetryMapping {
        TelemetryMapping {
            usage: usage_record(record, position),
            account_id: record.string("user.account_id").map(str::to_owned),
        }
    }
}

/// The usage of the response a record reports, if it reports one.
pub(crate) fn usage_record(record: &TelemetryRecord, position: u64) -> Option<UsageRecord> {
    if record.signal != OtelSignal::Logs {
        return None;
    }
    if record
        .string("event.kind")
        .is_some_and(|kind| kind != RESPONSE_COMPLETED)
    {
        return None;
    }
    let input = record.count("input_token_count")?;
    let output = record.count("output_token_count")?;
    let conversation = record.string("conversation.id")?;
    let cached = record.count("cached_token_count").unwrap_or(0);
    let raw: Map<String, Value> = TOKEN_ATTRIBUTES
        .iter()
        .filter_map(|name| {
            record
                .attribute(name)
                .map(|value| ((*name).to_owned(), value.clone()))
        })
        .collect();
    let at = record.time.or_else(|| {
        record
            .string("event.timestamp")
            .and_then(|text| Timestamp::parse_rfc3339(text).ok())
    });
    Some(UsageRecord {
        source: UsageSource::Otel,
        request_id: format!("{conversation}:{position}"),
        session_id: Some(SessionId::new(conversation)),
        turn_id: None,
        at,
        model_requested: record.string("model").map(str::to_owned),
        model_served: None,
        tokens: TokenCounts {
            input_uncached: input.saturating_sub(cached),
            cache_read: cached,
            cache_write: 0,
            output,
            reasoning: record.count("reasoning_token_count"),
        },
        raw_usage_json: Value::Object(raw),
        request_id_derived: true,
    })
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn record(name: &str, attributes: Value) -> TelemetryRecord {
        TelemetryRecord {
            attributes: attributes.as_object().cloned().unwrap_or_default(),
            resource: json!({ "service.name": "codex_cli_rs", "colonyctl.job_id": "12" })
                .as_object()
                .cloned()
                .unwrap_or_default(),
            ..TelemetryRecord::new(OtelSignal::Logs, name)
        }
    }

    fn response(input: Value, cached: Value, output: u64) -> TelemetryRecord {
        record(
            "codex.sse_event",
            json!({
                "event.name": "codex.sse_event",
                "event.kind": "response.completed",
                "event.timestamp": "2026-12-22T10:00:00.000Z",
                "conversation.id": "thr_1",
                "model": "gpt-6.2-sol",
                "user.account_id": "account-1",
                "user.email": "user@example.test",
                "input_token_count": input,
                "cached_token_count": cached,
                "output_token_count": output,
                "reasoning_token_count": 10,
                "tool_token_count": 0,
            }),
        )
    }

    /// A completed response becomes a usage record with a derived id; Codex's input
    /// counts include cached tokens.
    #[test]
    fn a_completed_response_is_a_request() {
        let mapping = CodexTelemetry.map(&response(json!(1000), json!(200), 50), 3);
        let usage = mapping.usage.unwrap_or_else(|| panic!("no usage"));
        assert_eq!(usage.source, UsageSource::Otel);
        assert_eq!(usage.request_id, "thr_1:3");
        assert!(usage.request_id_derived);
        assert_eq!(usage.session_id, Some(SessionId::new("thr_1")));
        assert_eq!(usage.model_requested.as_deref(), Some("gpt-6.2-sol"));
        assert_eq!(
            usage.tokens,
            TokenCounts {
                input_uncached: 800,
                cache_read: 200,
                cache_write: 0,
                output: 50,
                reasoning: Some(10),
            }
        );
        assert_eq!(
            usage.raw_usage_json,
            json!({
                "input_token_count": 1000, "cached_token_count": 200, "output_token_count": 50,
                "reasoning_token_count": 10, "tool_token_count": 0
            })
        );
        assert!(usage.at.is_some());
        assert_eq!(mapping.account_id.as_deref(), Some("account-1"));
    }

    /// Counts sent as text are read too, and a missing cached count is zero.
    #[test]
    fn counts_are_read_leniently() {
        let mut text = response(json!("27192"), json!("13432"), 137);
        let usage = usage_record(&text, 1).unwrap_or_else(|| panic!("no usage"));
        assert_eq!(usage.tokens.input_uncached, 27_192 - 13_432);
        assert_eq!(usage.tokens.cache_read, 13_432);
        text.attributes.remove("cached_token_count");
        let usage = usage_record(&text, 1).unwrap_or_else(|| panic!("no usage"));
        assert_eq!(usage.tokens.input_uncached, 27_192);
        assert_eq!(usage.tokens.cache_read, 0);
    }

    #[test]
    fn other_records_are_no_requests() {
        let prompt = record(
            "codex.user_prompt",
            json!({ "conversation.id": "thr_1", "prompt_length": 12, "user.account_id": "account-1" }),
        );
        let mapping = CodexTelemetry.map(&prompt, 1);
        assert!(mapping.usage.is_none());
        assert_eq!(mapping.account_id.as_deref(), Some("account-1"));

        let mut created = response(json!(10), json!(0), 1);
        created
            .attributes
            .insert("event.kind".into(), json!("response.created"));
        assert!(usage_record(&created, 1).is_none());

        let mut anonymous = response(json!(10), json!(0), 1);
        anonymous.attributes.remove("conversation.id");
        assert!(usage_record(&anonymous, 1).is_none());

        let mut metric = response(json!(10), json!(0), 1);
        metric.signal = OtelSignal::Metrics;
        assert!(usage_record(&metric, 1).is_none());

        let mut no_kind = response(json!(10), json!(0), 1);
        no_kind.attributes.remove("event.kind");
        assert!(usage_record(&no_kind, 1).is_some());
    }

    #[test]
    fn the_account_and_content_are_not_kept() {
        for name in [
            "user.account_id",
            "user.email",
            "prompt",
            "arguments",
            "output",
            "service.name",
        ] {
            assert!(!CodexTelemetry.keep_attribute(name), "{name}");
        }
        for name in ["conversation.id", "input_token_count", "model", "tool_name"] {
            assert!(CodexTelemetry.keep_attribute(name), "{name}");
        }
        assert!(!CodexTelemetry.keep_body(&response(json!(1), json!(0), 1)));
        assert!(CodexTelemetry.maps_usage());
    }
}
