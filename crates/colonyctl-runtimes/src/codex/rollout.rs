//! Per-request usage in Codex's rollout file, the usage of record for Codex jobs
//! (`docs/data-model.md` §4, spike S4).
//!
//! A rollout file is JSON Lines; every line is a `RolloutLine` of `codex-rs/history`:
//! `timestamp` (RFC 3339), an optional `ordinal`, and a `RolloutItem` flattened into the
//! line as `type` plus `payload` (`session_meta`, `response_item`, `event_msg`,
//! `turn_context`, `token_usage_record` and more). In Codex 0.180 a `token_usage_record`
//! line holds a `TokenUsageRecord` of `codex-rs/protocol`, the usage of one completed
//! response:
//!
//! ```json
//! {"timestamp": "...", "ordinal": 7, "type": "token_usage_record", "payload": {
//!   "thread_id": "...", "turn_id": "...", "session_id": "...", "root_turn_id": "...",
//!   "response_id": "resp_...", "model": "...",
//!   "usage": {"input_tokens": 0, "cached_input_tokens": 0, "cache_write_input_tokens": 0,
//!             "output_tokens": 0, "reasoning_output_tokens": 0, "total_tokens": 0},
//!   "turn_token_usage": {...}, "thread_token_usage": {...}}}
//! ```
//!
//! Spike S4 found these records, one per response, adding up exactly to the protocol's
//! cumulative totals (`thread/tokenUsage/updated`); `event_msg` lines of type
//! `token_count` hold running totals and are not requests. Each record becomes a
//! [`UsageRecord`] of source [`UsageSource::CodexRollout`] keyed by `response_id`, with
//! the token classes normalised ([`codex_token_counts`]): `input_tokens` include cached
//! tokens, so `inputUncached = input_tokens - cached_input_tokens`; `cacheRead =
//! cached_input_tokens`, `cacheWrite = cache_write_input_tokens`, `output =
//! output_tokens` (reasoning included), `reasoning = reasoning_output_tokens`. Its
//! `rawUsageJson` holds the record's three usage objects as received: `usage`, and the
//! running totals `turn_token_usage` and `thread_token_usage` after the response. The
//! last record's `thread_token_usage` is the rollout's own cumulative total, which the
//! hub compares with the sum of the records (`docs/data-model.md` §4).
//!
//! The parser is lenient and does no I/O, so `colonyctl reprocess` can call it on an
//! uploaded rollout: lines of other kinds, and fields it does not know, are skipped; a
//! line that is not JSON, or a `token_usage_record` without a response id or token
//! counts, is counted as unreadable and never fails anything. A response id seen twice
//! is read once. Codex compresses rollout files older than seven days (`.jsonl.zst`);
//! those are not read.

use std::collections::HashSet;

use colonyctl_protocol::Timestamp;
use colonyctl_protocol::ids::{SessionId, TurnId};
use colonyctl_protocol::usage::{TokenCounts, UsageRecord, UsageSource};
use serde_json::Value;

use crate::runtime::TranscriptUsage;

/// The rollout item that holds the usage of one response.
pub const TOKEN_USAGE_RECORD: &str = "token_usage_record";

/// The rollout item that describes the session (its `payload.id` is the thread id).
const SESSION_META: &str = "session_meta";

/// Reads the `token_usage_record` lines of a rollout file. `session` is the session the
/// file belongs to, used for records that name no thread when the file has no
/// `session_meta` line either.
pub fn rollout_usage(bytes: &[u8], session: Option<&SessionId>) -> TranscriptUsage {
    let mut usage = TranscriptUsage::new(UsageSource::CodexRollout);
    let mut seen = HashSet::new();
    let mut meta_session: Option<SessionId> = None;
    for (index, line) in bytes.split(|b| *b == b'\n').enumerate() {
        let number = index + 1;
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        if line.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        let value: Value = match serde_json::from_slice(line) {
            Ok(value @ Value::Object(_)) => value,
            Ok(_) => {
                usage.skip(|| format!("line {number} is not a JSON object"));
                continue;
            }
            Err(e) => {
                usage.skip(|| format!("line {number} is not JSON: {e}"));
                continue;
            }
        };
        match value["type"].as_str() {
            Some(TOKEN_USAGE_RECORD) => {}
            Some(SESSION_META) => {
                if meta_session.is_none() {
                    meta_session = non_empty(&value["payload"]["id"]).map(SessionId::new);
                }
                continue;
            }
            _ => continue,
        }
        let fallback = meta_session.as_ref().or(session);
        match record(&value, fallback) {
            Ok(record) => {
                if seen.insert(record.request_id.clone()) {
                    usage.records.push(record);
                }
            }
            Err(problem) => usage.skip(|| format!("line {number}: {problem}")),
        }
    }
    usage
}

/// The usage record of one `token_usage_record` line.
fn record(line: &Value, session: Option<&SessionId>) -> Result<UsageRecord, String> {
    let payload = &line["payload"];
    let response_id = non_empty(&payload["response_id"]).ok_or("no `response_id`")?;
    let usage = payload
        .get("usage")
        .filter(|u| u.is_object())
        .ok_or("no `usage` object")?;
    let tokens = codex_token_counts(usage).map_err(|e| format!("`usage`: {e}"))?;
    let mut raw = serde_json::Map::new();
    for name in USAGE_OBJECTS {
        if let Some(object) = payload.get(name).filter(|u| u.is_object()) {
            raw.insert(name.to_owned(), object.clone());
        }
    }
    let session_id = non_empty(&payload["thread_id"])
        .map(SessionId::new)
        .or_else(|| session.cloned());
    Ok(UsageRecord {
        source: UsageSource::CodexRollout,
        request_id: response_id.to_owned(),
        session_id,
        turn_id: non_empty(&payload["turn_id"]).map(TurnId::new),
        at: line["timestamp"]
            .as_str()
            .and_then(|text| Timestamp::parse_rfc3339(text).ok()),
        model_requested: non_empty(&payload["model"]).map(str::to_owned),
        model_served: None,
        tokens,
        raw_usage_json: Value::Object(raw),
        request_id_derived: false,
    })
}

/// The usage objects of a `token_usage_record` kept in `rawUsageJson`: the response's
/// own, and the turn's and the thread's running totals after it.
pub const USAGE_OBJECTS: [&str; 3] = ["usage", "turn_token_usage", "thread_token_usage"];

/// Normalised token classes of a Codex `TokenUsage` object (`input_tokens`,
/// `cached_input_tokens`, `cache_write_input_tokens`, `output_tokens`,
/// `reasoning_output_tokens`): `input_tokens` include cached tokens, and reasoning is
/// part of output (a larger reasoning count contradicts that and is left out). Input and
/// output are required, the others default to zero (reasoning to unknown).
pub fn codex_token_counts(usage: &Value) -> Result<TokenCounts, String> {
    let count = |name: &str| -> Result<Option<u64>, String> {
        match usage.get(name) {
            None | Some(Value::Null) => Ok(None),
            Some(value) => read_count(value)
                .map(Some)
                .ok_or_else(|| format!("`{name}` is not a token count: {value}")),
        }
    };
    let input = count("input_tokens")?.ok_or("no `input_tokens`")?;
    let output = count("output_tokens")?.ok_or("no `output_tokens`")?;
    let cached = count("cached_input_tokens")?.unwrap_or(0);
    let cache_write = count("cache_write_input_tokens")?.unwrap_or(0);
    let reasoning = count("reasoning_output_tokens")?.filter(|r| *r <= output);
    Ok(TokenCounts {
        input_uncached: input.saturating_sub(cached),
        cache_read: cached,
        cache_write,
        output,
        reasoning,
    })
}

/// A non-empty string value.
fn non_empty(value: &Value) -> Option<&str> {
    value.as_str().filter(|text| !text.is_empty())
}

/// A token count: a non-negative integer, or a whole non-negative number written as a
/// float.
fn read_count(value: &Value) -> Option<u64> {
    let number = value.as_number()?;
    number.as_u64().or_else(|| {
        number
            .as_f64()
            .filter(|f| f.is_finite() && *f >= 0.0 && f.fract() == 0.0 && *f <= u64::MAX as f64)
            .map(|f| f as u64)
    })
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    /// The hand-written rollout fixture, without its comment lines.
    fn fixture() -> String {
        include_str!("../../tests/fixtures/codex/rollout-usage.jsonl")
            .lines()
            .filter(|line| !line.starts_with('#'))
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn line(payload: Value) -> String {
        json!({ "timestamp": "2026-12-22T10:00:00.000Z", "type": "token_usage_record", "payload": payload })
            .to_string()
    }

    fn payload(response_id: &str, input: u64, cached: u64, output: u64) -> Value {
        json!({
            "thread_id": "thr_1", "turn_id": "turn_1", "session_id": "thr_1", "root_turn_id": "turn_1",
            "response_id": response_id, "model": "gpt-test",
            "usage": { "input_tokens": input, "cached_input_tokens": cached, "cache_write_input_tokens": 0,
                       "output_tokens": output, "reasoning_output_tokens": 0, "total_tokens": input + output },
            "turn_token_usage": {}, "thread_token_usage": {}
        })
    }

    /// Spike S4's numbers: two responses that add up to the protocol totals (input
    /// 27,192, cached 13,432, output 137).
    #[test]
    fn the_fixture_adds_up_to_the_totals() {
        let session = SessionId::new("not-used");
        let usage = rollout_usage(fixture().as_bytes(), Some(&session));
        assert_eq!(usage.source, UsageSource::CodexRollout);
        assert_eq!((usage.unreadable, usage.problem.as_deref()), (0, None));
        let ids: Vec<&str> = usage
            .records
            .iter()
            .map(|r| r.request_id.as_str())
            .collect();
        assert_eq!(ids, ["resp_01a", "resp_01b"]);
        let sum = usage
            .records
            .iter()
            .fold(TokenCounts::default(), |sum, r| sum + r.tokens);
        assert_eq!(
            sum,
            TokenCounts {
                input_uncached: 27_192 - 13_432,
                cache_read: 13_432,
                cache_write: 0,
                output: 137,
                reasoning: Some(51),
            }
        );
        let first = &usage.records[0];
        let thread = "019b4a3e-5c10-7d21-8e32-4f5a6b7c8d01";
        assert_eq!(first.session_id, Some(SessionId::new(thread)));
        assert_eq!(first.turn_id.as_ref().map(TurnId::as_str), Some("turn-1"));
        assert_eq!(first.model_requested.as_deref(), Some("gpt-6.2-sol"));
        assert_eq!(first.model_served, None);
        assert!(!first.request_id_derived);
        assert_eq!(
            first.at,
            Timestamp::parse_rfc3339("2026-12-22T09:41:07.512Z").ok()
        );
        assert_eq!(first.raw_usage_json["usage"]["input_tokens"], 13_500);
        assert_eq!(first.raw_usage_json["usage"]["cache_write_input_tokens"], 0);
        // The last record's running total of the thread is the sum of the records.
        let last = &usage.records[1].raw_usage_json["thread_token_usage"];
        assert_eq!(codex_token_counts(last), Ok(sum));
    }

    /// Unknown kinds and fields are skipped; broken lines are counted and the first
    /// problem kept; a record without what it needs is counted, not guessed.
    #[test]
    fn lenient_reading() {
        let mut no_usage = payload("resp_4", 1, 0, 1);
        if let Some(p) = no_usage.as_object_mut() {
            p.remove("usage");
        }
        let mut negative = payload("resp_5", 1, 0, 1);
        negative["usage"]["output_tokens"] = json!(-3);
        let mut extra = payload("resp_2", 100, 40, 9);
        extra["usage"]["future_tokens"] = json!(5);
        extra["future_field"] = json!({"a": 1});
        let text = [
            r#"{"timestamp":"2026-12-22T10:00:00Z","type":"session_meta","payload":{"id":"thr_meta"}}"#.to_owned(),
            r#"{"timestamp":"2026-12-22T10:00:00Z","type":"some_future_item","payload":{"x":1}}"#.to_owned(),
            line(payload("resp_1", 10, 0, 2)),
            "this line is not JSON".to_owned(),
            line(json!({ "response_id": "", "usage": {"input_tokens": 1, "output_tokens": 1} })),
            line(no_usage),
            line(negative),
            "[1, 2]".to_owned(),
            line(extra),
            String::new(),
            "   ".to_owned(),
        ]
        .join("\r\n");
        let usage = rollout_usage(text.as_bytes(), None);
        let ids: Vec<&str> = usage
            .records
            .iter()
            .map(|r| r.request_id.as_str())
            .collect();
        assert_eq!(ids, ["resp_1", "resp_2"]);
        assert_eq!(usage.unreadable, 5);
        let problem = usage.problem.unwrap_or_default();
        assert!(problem.starts_with("line 4 is not JSON"), "{problem}");
        assert_eq!(usage.records[1].tokens.input_uncached, 60);
        assert_eq!(usage.records[1].raw_usage_json["usage"]["future_tokens"], 5);
        assert_eq!(
            usage.records[1].raw_usage_json["turn_token_usage"],
            json!({})
        );
        assert!(
            usage.records[1]
                .raw_usage_json
                .get("future_field")
                .is_none()
        );
    }

    /// The thread comes from the record, else the `session_meta` line, else the caller.
    #[test]
    fn the_session_of_a_record() {
        let mut anonymous = payload("resp_1", 1, 0, 1);
        if let Some(p) = anonymous.as_object_mut() {
            p.remove("thread_id");
        }
        let given = SessionId::new("thr_given");
        let bare = line(anonymous.clone());
        let usage = rollout_usage(bare.as_bytes(), Some(&given));
        assert_eq!(usage.records[0].session_id, Some(given.clone()));
        let with_meta = format!(
            "{}\n{bare}",
            r#"{"timestamp":"2026-12-22T10:00:00Z","type":"session_meta","payload":{"id":"thr_meta"}}"#
        );
        let usage = rollout_usage(with_meta.as_bytes(), Some(&given));
        assert_eq!(
            usage.records[0].session_id,
            Some(SessionId::new("thr_meta"))
        );
        let named = line(payload("resp_2", 1, 0, 1));
        let usage = rollout_usage(named.as_bytes(), Some(&given));
        assert_eq!(usage.records[0].session_id, Some(SessionId::new("thr_1")));
    }

    /// A response id is read once; reasoning above output and counts written as floats
    /// are handled without failing.
    #[test]
    fn duplicates_and_odd_counts() {
        let mut odd = payload("resp_2", 10, 0, 4);
        odd["usage"]["reasoning_output_tokens"] = json!(9);
        odd["usage"]["input_tokens"] = json!(10.0);
        let mut writes = payload("resp_4", 50, 10, 2);
        writes["usage"]["cache_write_input_tokens"] = json!(30);
        let mut cached_missing = payload("resp_3", 7, 0, 1);
        if let Some(u) = cached_missing["usage"].as_object_mut() {
            u.remove("cached_input_tokens");
        }
        let text = [
            line(payload("resp_1", 10, 5, 1)),
            line(payload("resp_1", 10, 5, 1)),
            line(odd),
            line(cached_missing),
            line(writes),
        ]
        .join("\n");
        let usage = rollout_usage(text.as_bytes(), None);
        assert_eq!(usage.records.len(), 4);
        assert_eq!(
            usage.records[3].tokens,
            TokenCounts {
                input_uncached: 40,
                cache_read: 10,
                cache_write: 30,
                output: 2,
                reasoning: Some(0),
            }
        );
        assert_eq!(usage.unreadable, 0);
        assert_eq!(usage.records[1].tokens.input_uncached, 10);
        assert_eq!(usage.records[1].tokens.reasoning, None);
        assert_eq!(usage.records[2].tokens.cache_read, 0);
        assert_eq!(usage.records[2].tokens.input_uncached, 7);
    }

    #[test]
    fn nothing_to_read() {
        let usage = rollout_usage(b"", None);
        assert!(usage.records.is_empty());
        assert_eq!(usage.unreadable, 0);
        let usage = rollout_usage(b"{\"type\":\"session_meta\"}\n", None);
        assert!(usage.records.is_empty());
        assert_eq!(usage.unreadable, 0);
    }
}
