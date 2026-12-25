//! Timestamps on the wire.

use std::borrow::Cow;
use std::fmt;
use std::str::FromStr;

use schemars::{JsonSchema, Schema, SchemaGenerator, json_schema};
use serde::{Deserialize, Deserializer, Serialize, Serializer, de};
use time::format_description::well_known::Rfc3339;
use time::{OffsetDateTime, UtcOffset};

/// A point in time, serialised as an RFC 3339 string in UTC (for example
/// `2026-12-22T14:58:03.120Z`).
///
/// Node time and hub time are both carried as `Timestamp`; which clock a field refers to
/// is stated in its documentation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Timestamp(OffsetDateTime);

/// Errors when creating or parsing a [`Timestamp`].
#[derive(Debug, thiserror::Error)]
pub enum TimestampError {
    /// The text is not a valid RFC 3339 timestamp.
    #[error("invalid RFC 3339 timestamp: {0}")]
    Parse(#[from] time::error::Parse),
    /// The value is outside the supported range.
    #[error("timestamp out of range: {0}")]
    Range(#[from] time::error::ComponentRange),
}

impl Timestamp {
    /// The current time of this machine's clock.
    pub fn now() -> Self {
        Self(OffsetDateTime::now_utc())
    }

    /// Creates a timestamp from milliseconds since the Unix epoch.
    pub fn from_unix_millis(millis: i64) -> Result<Self, TimestampError> {
        let nanos = i128::from(millis) * 1_000_000;
        Ok(Self(OffsetDateTime::from_unix_timestamp_nanos(nanos)?))
    }

    /// Milliseconds since the Unix epoch (rounded towards negative infinity).
    pub fn unix_millis(&self) -> i128 {
        self.0.unix_timestamp_nanos().div_euclid(1_000_000)
    }

    /// Parses an RFC 3339 timestamp with any offset and converts it to UTC.
    pub fn parse_rfc3339(text: &str) -> Result<Self, TimestampError> {
        let parsed = OffsetDateTime::parse(text, &Rfc3339)?;
        Ok(Self::from(parsed))
    }

    /// The timestamp as a [`time::OffsetDateTime`] in UTC.
    pub const fn as_offset_date_time(&self) -> OffsetDateTime {
        self.0
    }
}

impl From<OffsetDateTime> for Timestamp {
    fn from(value: OffsetDateTime) -> Self {
        Self(value.to_offset(UtcOffset::UTC))
    }
}

impl fmt::Display for Timestamp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let text = self.0.format(&Rfc3339).map_err(|_| fmt::Error)?;
        f.write_str(&text)
    }
}

impl FromStr for Timestamp {
    type Err = TimestampError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse_rfc3339(s)
    }
}

impl Serialize for Timestamp {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let text = self.0.format(&Rfc3339).map_err(serde::ser::Error::custom)?;
        serializer.serialize_str(&text)
    }
}

impl<'de> Deserialize<'de> for Timestamp {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = Cow::<'de, str>::deserialize(deserializer)?;
        Self::parse_rfc3339(&text).map_err(de::Error::custom)
    }
}

impl JsonSchema for Timestamp {
    fn schema_name() -> Cow<'static, str> {
        "Timestamp".into()
    }

    fn json_schema(_: &mut SchemaGenerator) -> Schema {
        json_schema!({
            "description": "An RFC 3339 timestamp in UTC.",
            "type": "string",
            "format": "date-time"
        })
    }
}

impl ts_rs::TS for Timestamp {
    type WithoutGenerics = Self;
    type OptionInnerType = Self;

    fn name(_: &ts_rs::Config) -> String {
        "string".to_owned()
    }

    fn inline(cfg: &ts_rs::Config) -> String {
        Self::name(cfg)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_in_utc() {
        let parsed = Timestamp::parse_rfc3339("2026-12-22T15:58:03.12+01:00");
        let Ok(ts) = parsed else {
            panic!("parse failed: {parsed:?}");
        };
        assert_eq!(ts.to_string(), "2026-12-22T14:58:03.12Z");
        let json = serde_json::to_string(&ts).unwrap_or_default();
        assert_eq!(json, "\"2026-12-22T14:58:03.12Z\"");
        let back: Timestamp = serde_json::from_str(&json).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(back, ts);
    }

    #[test]
    fn unix_millis_round_trip() {
        let ts = Timestamp::from_unix_millis(1_798_000_000_123).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(ts.unix_millis(), 1_798_000_000_123);
    }
}
