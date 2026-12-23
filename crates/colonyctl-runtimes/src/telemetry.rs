//! Agent telemetry as runtimes see it (architecture §9.1, ADR 0023).
//!
//! The node receives an agent's OpenTelemetry over HTTP, on one endpoint per attempt, and
//! turns every log record, metric data point and span into a [`TelemetryRecord`]: a
//! neutral form that does not depend on the OTLP types, so that runtimes (and later
//! `colonyctl reprocess`) read it without the receiver. A runtime that knows what its
//! agent emits offers a [`TelemetryMapper`] through [`crate::Runtime::telemetry`]: which
//! attributes may leave the node, which records are API requests (a [`UsageRecord`] of
//! source `otel`) and which name the agent account. Mappers are pure functions and do no
//! I/O.
//!
//! Whatever a mapper allows, attributes that identify people ([`is_personal_attribute`])
//! never leave the node, and a log record's body leaves it only when the mapper says so.

use std::fmt;

use colonyctl_protocol::Timestamp;
use colonyctl_protocol::node::OtelSignal;
use colonyctl_protocol::usage::UsageRecord;
use serde_json::{Map, Number, Value};

/// Attributes that identify a person or an organisation. They never leave the node,
/// whatever a runtime's allow-list says; an account id becomes an HMAC first.
pub const PERSONAL_ATTRIBUTES: [&str; 5] = [
    "user.email",
    "user.id",
    "user.account_id",
    "user.account_uuid",
    "organization.id",
];

/// Prefixes of attribute names that identify people (`enduser.*` of the OpenTelemetry
/// semantic conventions). Such attributes never leave the node either.
pub const PERSONAL_ATTRIBUTE_PREFIXES: [&str; 1] = ["enduser."];

/// Whether an attribute identifies a person or an organisation
/// ([`PERSONAL_ATTRIBUTES`], [`PERSONAL_ATTRIBUTE_PREFIXES`]).
pub fn is_personal_attribute(name: &str) -> bool {
    PERSONAL_ATTRIBUTES.contains(&name)
        || PERSONAL_ATTRIBUTE_PREFIXES
            .iter()
            .any(|prefix| name.starts_with(prefix))
}

/// One log record, metric data point or span, as the node received it on an attempt's
/// endpoint, before any filtering.
#[derive(Debug, Clone, PartialEq)]
pub struct TelemetryRecord {
    /// The signal it came with.
    pub signal: OtelSignal,
    /// A log record's event name (its `event.name` attribute, else the record's event
    /// name field), a metric's name, or a span's name; empty when there is none.
    pub name: String,
    /// The record's own time (a data point's or a span's start time), if it has one.
    pub time: Option<Timestamp>,
    /// The record's attributes (a data point's for metrics), as JSON values: strings,
    /// booleans, numbers, arrays and objects; bytes as base64 strings.
    pub attributes: Map<String, Value>,
    /// A metric data point's value (a histogram's or summary's sum).
    pub value: Option<Number>,
    /// More of the record: a log record's body, a histogram's count, minimum and
    /// maximum, a span's duration.
    pub body: Option<Value>,
    /// The attributes of the resource that sent the record (for example
    /// `service.name` and `colonyctl.job_id`).
    pub resource: Map<String, Value>,
}

impl TelemetryRecord {
    /// A record of `signal` named `name`, with nothing else yet.
    pub fn new(signal: OtelSignal, name: impl Into<String>) -> Self {
        Self {
            signal,
            name: name.into(),
            time: None,
            attributes: Map::new(),
            value: None,
            body: None,
            resource: Map::new(),
        }
    }

    /// An attribute of the record, or else of its resource.
    pub fn attribute(&self, name: &str) -> Option<&Value> {
        self.attributes
            .get(name)
            .or_else(|| self.resource.get(name))
    }

    /// A string attribute ([`TelemetryRecord::attribute`]); `None` for other types and
    /// empty strings.
    pub fn string(&self, name: &str) -> Option<&str> {
        self.attribute(name)
            .and_then(Value::as_str)
            .filter(|text| !text.is_empty())
    }

    /// A count attribute ([`TelemetryRecord::attribute`]), read leniently: a
    /// non-negative integer, a whole non-negative float, or a string of digits (exporters
    /// that format values as text send those).
    pub fn count(&self, name: &str) -> Option<u64> {
        match self.attribute(name)? {
            Value::Number(number) => number.as_u64().or_else(|| {
                number
                    .as_f64()
                    .filter(|f| f.is_finite() && *f >= 0.0 && f.fract() == 0.0)
                    .map(|f| f as u64)
            }),
            Value::String(text) => text.trim().parse().ok(),
            _ => None,
        }
    }
}

/// What a runtime reads from one record, besides the attributes it keeps.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct TelemetryMapping {
    /// The usage of one API request (source `otel`), if the record reports one.
    pub usage: Option<UsageRecord>,
    /// The agent account's id, if the record names it. It never leaves the node: the node
    /// sends `HMAC-SHA256(account HMAC key, id)` instead (`session_info.accountHmac`).
    pub account_id: Option<String>,
}

/// How a runtime reads its agent's telemetry. Shared by every attempt of the runtime;
/// what is specific to an attempt is passed in.
pub trait TelemetryMapper: Send + Sync + fmt::Debug {
    /// Whether an attribute (of a record or of its resource) may leave the node. The
    /// node never forwards [personal attributes](is_personal_attribute), whatever this
    /// says.
    fn keep_attribute(&self, name: &str) -> bool;

    /// Whether a log record's body may leave the node. Defaults to `false`: log bodies
    /// are free form and may hold anything. (Metric and span bodies hold numbers the
    /// node builds, and always may.)
    fn keep_body(&self, _record: &TelemetryRecord) -> bool {
        false
    }

    /// Whether [`TelemetryMapper::map`] ever reports usage. The node then reports the
    /// telemetry source complete for the attempt (`usage_summary`) when it closes the
    /// attempt's endpoint.
    fn maps_usage(&self) -> bool {
        false
    }

    /// Reads one record. `position` is the 1-based position a usage record from this
    /// record would have among the attempt's telemetry usage records, for request ids the
    /// mapper derives itself; such ids start with the agent session's id and are marked
    /// `requestIdDerived`.
    fn map(&self, record: &TelemetryRecord, position: u64) -> TelemetryMapping;
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn personal_attributes() {
        for name in PERSONAL_ATTRIBUTES {
            assert!(is_personal_attribute(name), "{name}");
        }
        assert!(is_personal_attribute("enduser.id"));
        assert!(!is_personal_attribute("user.agent"));
        assert!(!is_personal_attribute("model"));
    }

    #[test]
    fn attributes_are_read_leniently() {
        let record = TelemetryRecord {
            attributes: json!({
                "int": 12, "float": 3.0, "fraction": 2.5, "text": " 40 ", "negative": -1,
                "empty": "", "flag": true
            })
            .as_object()
            .cloned()
            .unwrap_or_default(),
            resource: json!({ "service.name": "codex", "int": 99 })
                .as_object()
                .cloned()
                .unwrap_or_default(),
            ..TelemetryRecord::new(OtelSignal::Logs, "x")
        };
        assert_eq!(record.count("int"), Some(12), "the record wins");
        assert_eq!(record.count("float"), Some(3));
        assert_eq!(record.count("fraction"), None);
        assert_eq!(record.count("text"), Some(40));
        assert_eq!(record.count("negative"), None);
        assert_eq!(record.count("flag"), None);
        assert_eq!(record.count("missing"), None);
        assert_eq!(record.string("service.name"), Some("codex"));
        assert_eq!(record.string("empty"), None);
        assert_eq!(record.string("int"), None);
    }
}
