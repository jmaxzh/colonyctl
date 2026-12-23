//! OTLP export requests to neutral [`TelemetryRecord`]s: one per log record, metric data
//! point and span, each with its resource's attributes.

use base64::Engine as _;
use colonyctl_protocol::Timestamp;
use colonyctl_protocol::node::OtelSignal;
use colonyctl_runtimes::TelemetryRecord;
use opentelemetry_proto::tonic::collector::logs::v1::ExportLogsServiceRequest;
use opentelemetry_proto::tonic::collector::metrics::v1::ExportMetricsServiceRequest;
use opentelemetry_proto::tonic::collector::trace::v1::ExportTraceServiceRequest;
use opentelemetry_proto::tonic::common::v1::{AnyValue, KeyValue, any_value};
use opentelemetry_proto::tonic::metrics::v1::{metric, number_data_point};
use opentelemetry_proto::tonic::resource::v1::Resource;
use serde_json::{Map, Number, Value, json};

/// The attribute a log record's event name is in (OpenTelemetry's event conventions, which
/// Codex and Claude Code follow).
const EVENT_NAME_ATTRIBUTE: &str = "event.name";

/// Log records: the name is the `event.name` attribute, else the record's event name.
pub(super) fn logs(request: ExportLogsServiceRequest) -> Vec<TelemetryRecord> {
    let mut records = Vec::new();
    for resource_logs in request.resource_logs {
        let resource = resource_attributes(resource_logs.resource);
        for scope in resource_logs.scope_logs {
            for log in scope.log_records {
                let attributes = attributes(log.attributes);
                let name = attributes
                    .get(EVENT_NAME_ATTRIBUTE)
                    .and_then(Value::as_str)
                    .map(str::to_owned)
                    .unwrap_or(log.event_name);
                records.push(TelemetryRecord {
                    time: time(log.time_unix_nano).or_else(|| time(log.observed_time_unix_nano)),
                    attributes,
                    body: log.body.map(any_value),
                    resource: resource.clone(),
                    ..TelemetryRecord::new(OtelSignal::Logs, name)
                });
            }
        }
    }
    records
}

/// Metric data points: gauges and sums with their value; histograms and summaries with
/// their sum as the value and their count (histograms also minimum and maximum) in the
/// body.
pub(super) fn metrics(request: ExportMetricsServiceRequest) -> Vec<TelemetryRecord> {
    let mut records = Vec::new();
    for resource_metrics in request.resource_metrics {
        let resource = resource_attributes(resource_metrics.resource);
        for scope in resource_metrics.scope_metrics {
            for metric in scope.metrics {
                let point = |time_nanos: u64, attrs: Vec<KeyValue>| TelemetryRecord {
                    time: time(time_nanos),
                    attributes: attributes(attrs),
                    resource: resource.clone(),
                    ..TelemetryRecord::new(OtelSignal::Metrics, metric.name.clone())
                };
                match metric.data {
                    Some(metric::Data::Gauge(gauge)) => {
                        for p in gauge.data_points {
                            let value = p.value.and_then(number_value);
                            records.push(TelemetryRecord {
                                value,
                                ..point(p.time_unix_nano, p.attributes)
                            });
                        }
                    }
                    Some(metric::Data::Sum(sum)) => {
                        for p in sum.data_points {
                            let value = p.value.and_then(number_value);
                            records.push(TelemetryRecord {
                                value,
                                ..point(p.time_unix_nano, p.attributes)
                            });
                        }
                    }
                    Some(metric::Data::Histogram(histogram)) => {
                        for p in histogram.data_points {
                            records.push(TelemetryRecord {
                                value: p.sum.and_then(Number::from_f64),
                                body: Some(json!({ "count": p.count, "min": p.min, "max": p.max })),
                                ..point(p.time_unix_nano, p.attributes)
                            });
                        }
                    }
                    Some(metric::Data::ExponentialHistogram(histogram)) => {
                        for p in histogram.data_points {
                            records.push(TelemetryRecord {
                                value: p.sum.and_then(Number::from_f64),
                                body: Some(json!({ "count": p.count, "min": p.min, "max": p.max })),
                                ..point(p.time_unix_nano, p.attributes)
                            });
                        }
                    }
                    Some(metric::Data::Summary(summary)) => {
                        for p in summary.data_points {
                            records.push(TelemetryRecord {
                                value: Number::from_f64(p.sum),
                                body: Some(json!({ "count": p.count })),
                                ..point(p.time_unix_nano, p.attributes)
                            });
                        }
                    }
                    None => {}
                }
            }
        }
    }
    records
}

/// Spans: the start time, and the duration in milliseconds in the body.
pub(super) fn traces(request: ExportTraceServiceRequest) -> Vec<TelemetryRecord> {
    let mut records = Vec::new();
    for resource_spans in request.resource_spans {
        let resource = resource_attributes(resource_spans.resource);
        for scope in resource_spans.scope_spans {
            for span in scope.spans {
                let duration_ms = span
                    .end_time_unix_nano
                    .checked_sub(span.start_time_unix_nano)
                    .map(|nanos| nanos as f64 / 1e6)
                    .and_then(Number::from_f64);
                records.push(TelemetryRecord {
                    time: time(span.start_time_unix_nano),
                    attributes: attributes(span.attributes),
                    body: duration_ms.map(|ms| json!({ "durationMs": ms })),
                    resource: resource.clone(),
                    ..TelemetryRecord::new(OtelSignal::Traces, span.name)
                });
            }
        }
    }
    records
}

fn resource_attributes(resource: Option<Resource>) -> Map<String, Value> {
    resource
        .map(|r| attributes(r.attributes))
        .unwrap_or_default()
}

fn attributes(list: Vec<KeyValue>) -> Map<String, Value> {
    list.into_iter()
        .map(|kv| (kv.key, kv.value.map_or(Value::Null, any_value)))
        .collect()
}

/// An OTLP value as JSON; bytes as base64, numbers that JSON cannot hold (NaN, infinity)
/// as `null`.
fn any_value(value: AnyValue) -> Value {
    match value.value {
        Some(any_value::Value::StringValue(text)) => Value::String(text),
        Some(any_value::Value::BoolValue(flag)) => Value::Bool(flag),
        Some(any_value::Value::IntValue(int)) => Value::Number(int.into()),
        Some(any_value::Value::DoubleValue(float)) => {
            Number::from_f64(float).map_or(Value::Null, Value::Number)
        }
        Some(any_value::Value::ArrayValue(array)) => {
            Value::Array(array.values.into_iter().map(any_value).collect())
        }
        Some(any_value::Value::KvlistValue(list)) => Value::Object(attributes(list.values)),
        Some(any_value::Value::BytesValue(bytes)) => {
            Value::String(base64::engine::general_purpose::STANDARD.encode(bytes))
        }
        _ => Value::Null,
    }
}

fn number_value(value: number_data_point::Value) -> Option<Number> {
    match value {
        number_data_point::Value::AsDouble(float) => Number::from_f64(float),
        number_data_point::Value::AsInt(int) => Some(int.into()),
    }
}

/// A time in nanoseconds since the Unix epoch; 0 means none.
fn time(nanos: u64) -> Option<Timestamp> {
    if nanos == 0 {
        return None;
    }
    i64::try_from(nanos / 1_000_000)
        .ok()
        .and_then(|millis| Timestamp::from_unix_millis(millis).ok())
}
