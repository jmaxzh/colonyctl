//! Token usage and rate limits (architecture §9.2, ADR 0016).
//!
//! Usage is recorded with one row per API request, deduplicated by
//! `(source, requestId)`, with normalised token classes. Cumulative totals reported by a
//! runtime are kept separately and used for reconciliation only.

use std::ops::Add;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use ts_rs::TS;

use crate::Timestamp;
use crate::domain::RuntimeId;
use crate::ids::{SessionId, TurnId};

/// Normalised token classes. This is where vendors' different definitions of "input" are
/// reconciled: for Codex, whose `input_tokens` include cached tokens,
/// `inputUncached = input_tokens - cached_input_tokens`.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema, TS,
)]
#[serde(rename_all = "camelCase")]
pub struct TokenCounts {
    /// Input tokens not served from the prompt cache.
    pub input_uncached: u64,
    /// Input tokens read from the prompt cache.
    pub cache_read: u64,
    /// Input tokens written to the prompt cache.
    pub cache_write: u64,
    /// Output tokens, including reasoning tokens.
    pub output: u64,
    /// Reasoning tokens (part of `output`), when the vendor reports them.
    pub reasoning: Option<u64>,
}

impl TokenCounts {
    /// All input classes plus output (reasoning is already part of output).
    pub const fn total(&self) -> u64 {
        self.input_uncached
            .saturating_add(self.cache_read)
            .saturating_add(self.cache_write)
            .saturating_add(self.output)
    }
}

impl Add for TokenCounts {
    type Output = Self;

    /// Adds every class; `reasoning` stays `None` only if both sides are `None`.
    fn add(self, rhs: Self) -> Self {
        let reasoning = match (self.reasoning, rhs.reasoning) {
            (None, None) => None,
            (a, b) => Some(a.unwrap_or(0).saturating_add(b.unwrap_or(0))),
        };
        Self {
            input_uncached: self.input_uncached.saturating_add(rhs.input_uncached),
            cache_read: self.cache_read.saturating_add(rhs.cache_read),
            cache_write: self.cache_write.saturating_add(rhs.cache_write),
            output: self.output.saturating_add(rhs.output),
            reasoning,
        }
    }
}

/// Where a usage record came from. Part of the deduplication key.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum UsageSource {
    /// A `token_usage_record` in the Codex rollout file (authoritative for Codex; the id is
    /// the `response_id`).
    CodexRollout,
    /// A Claude Code stream-json message (the id is the API `request_id`).
    ClaudeStream,
    /// A Claude Code transcript entry (the id is `requestId`).
    ClaudeTranscript,
    /// The agent's OpenTelemetry (cross-checking and latency only).
    Otel,
    /// An ACP agent's own report.
    Acp,
}

/// Token usage of one API request made by an agent.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct UsageRecord {
    /// Where the record came from.
    pub source: UsageSource,
    /// The vendor's request or response id; with `source` the deduplication key.
    pub request_id: String,
    /// The agent session.
    pub session_id: Option<SessionId>,
    /// The turn, if known.
    pub turn_id: Option<TurnId>,
    /// When the request was made (node clock), if known.
    pub at: Option<Timestamp>,
    /// The model the agent asked for.
    pub model_requested: Option<String>,
    /// The model that served the request, if the vendor reports it.
    pub model_served: Option<String>,
    /// Normalised token classes.
    #[serde(flatten)]
    pub tokens: TokenCounts,
    /// The vendor's usage object exactly as received.
    pub raw_usage_json: serde_json::Value,
}

/// Cumulative totals reported by a runtime (for example Codex protocol totals). Kept for
/// reconciliation only: they must equal the sum of the per-request records.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct CumulativeUsage {
    /// The agent session the totals belong to.
    pub session_id: Option<SessionId>,
    /// The totals.
    #[serde(flatten)]
    pub tokens: TokenCounts,
    /// The vendor's totals object exactly as received.
    pub raw_usage_json: serde_json::Value,
}

/// A snapshot of one quota window of an agent account, as seen on a node.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
pub struct RateLimitSnapshot {
    /// The runtime whose account this is.
    pub runtime: RuntimeId,
    /// The vendor's identifier of the limit (for example `primary`, `secondary`).
    pub limit_id: String,
    /// The account's plan, if reported.
    pub plan: Option<String>,
    /// The window length in minutes (300 for a five-hour window), if reported.
    pub window_minutes: Option<u32>,
    /// Units used in the window, if reported as a count.
    pub used: Option<u64>,
    /// Units allowed in the window, if reported as a count.
    pub limit: Option<u64>,
    /// Percentage of the window used (0-100), if reported as a percentage.
    pub used_percent: Option<f64>,
    /// When the window resets.
    pub resets_at: Option<Timestamp>,
    /// When the node observed this snapshot (node clock).
    pub observed_at: Timestamp,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn token_counts_add_and_total() {
        let a = TokenCounts {
            input_uncached: 10,
            cache_read: 5,
            cache_write: 0,
            output: 7,
            reasoning: None,
        };
        let b = TokenCounts {
            reasoning: Some(3),
            ..a
        };
        let sum = a + b;
        assert_eq!(sum.total(), 44);
        assert_eq!(sum.reasoning, Some(3));
    }
}
