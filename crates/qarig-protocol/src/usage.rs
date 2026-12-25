//! Token usage and rate limits (architecture §9.2, ADR 0016).
//!
//! Usage is recorded with one row per API request, deduplicated by
//! `(source, requestId)`, with normalised token classes. Cumulative totals reported by a
//! runtime are kept separately and used for reconciliation only.

use std::borrow::Cow;
use std::ops::Add;

use schemars::{JsonSchema, Schema, SchemaGenerator};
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

    /// What came on top of `earlier`, class by class, or `None` when a class is smaller.
    pub fn since(&self, earlier: &Self) -> Option<Self> {
        Some(Self {
            input_uncached: self.input_uncached.checked_sub(earlier.input_uncached)?,
            cache_read: self.cache_read.checked_sub(earlier.cache_read)?,
            cache_write: self.cache_write.checked_sub(earlier.cache_write)?,
            output: self.output.checked_sub(earlier.output)?,
            reasoning: self
                .reasoning
                .map(|r| r.saturating_sub(earlier.reasoning.unwrap_or(0))),
        })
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
    /// The agent's OpenTelemetry. Authoritative for Claude Code (its
    /// `claude_code.api_request` events, keyed by the API request id, ADR 0023);
    /// cross-checking and latency only for Codex.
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
    /// Whether the node built `requestId` itself because the vendor gave none (for example
    /// from the session and the record's position). Such a record is never the usage of
    /// record (protocol 1.1). Left out when `false`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub request_id_derived: bool,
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
    /// Whether the vendor still allows requests in this window, if it says so (Claude
    /// Code's `rate_limit_event`; protocol 1.1).
    #[serde(default)]
    pub status: Option<RateLimitStatus>,
    /// The account's credits beyond its plan, if the vendor reports them (protocol 1.2):
    /// with credits an account can still run after a window reached 100 %.
    #[serde(default)]
    pub credits: Option<CreditsSnapshot>,
    /// Whether the account reached its spending limit, if the vendor says so (protocol
    /// 1.2). Then credits no longer help.
    #[serde(default)]
    pub spend_limit_reached: Option<bool>,
    /// Whether this is a window of the account's main limit (`true`) or of a limit of its
    /// own, for example of a single model (`false`), if the node can tell (protocol 1.2).
    /// Only the main limit decides whether the account can take work.
    #[serde(default)]
    pub main: Option<bool>,
}

/// Credits an agent account can use beyond its plan (protocol 1.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
pub struct CreditsSnapshot {
    /// Whether the account has credits left.
    pub has_credits: bool,
    /// Whether its credits are unlimited.
    pub unlimited: bool,
}

/// Whether an account's quota window still allows requests. Receivers read values of
/// later versions as `unknown`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum RateLimitStatus {
    /// Requests are allowed.
    Allowed,
    /// Requests are allowed, but the window is close to its limit.
    AllowedWarning,
    /// Requests are refused until the window resets.
    Rejected,
    /// A value of a later version. Only received, never sent.
    #[serde(other)]
    Unknown,
}

impl JsonSchema for RateLimitStatus {
    fn schema_name() -> Cow<'static, str> {
        "RateLimitStatus".into()
    }

    fn json_schema(_: &mut SchemaGenerator) -> Schema {
        crate::node::open_enum_schema(
            "Whether an account's quota window still allows requests. Receivers treat values they do not know as unknown.",
            &["allowed", "allowed_warning", "rejected"],
        )
    }
}

/// How an agent account is billed. Receivers read values of later versions as `unknown`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum BillingMode {
    /// A subscription plan (for example a ChatGPT or Claude plan): the real cost is quota.
    Subscription,
    /// Pay per use with an API key.
    Api,
    /// A value of a later version. Only received, never sent.
    #[serde(other)]
    Unknown,
}

impl JsonSchema for BillingMode {
    fn schema_name() -> Cow<'static, str> {
        "BillingMode".into()
    }

    fn json_schema(_: &mut SchemaGenerator) -> Schema {
        crate::node::open_enum_schema(
            "How an agent account is billed. Receivers treat values they do not know as unknown.",
            &["subscription", "api"],
        )
    }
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
