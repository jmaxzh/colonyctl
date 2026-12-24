//! What the quota snapshots of a node mean for new work (ADR 0025): per runtime, whether
//! its account has quota left, only credits, or nothing until a window resets. Not knowing
//! never keeps a node from a job.

use std::collections::BTreeMap;

use colonyctl_protocol::api::{QuotaState, QuotaView};
use colonyctl_protocol::domain::RuntimeId;
use colonyctl_protocol::usage::{RateLimitSnapshot, RateLimitStatus};

use crate::util::{ms_of, ts};

/// How long a window whose reset time is not known counts after the node observed it.
const UNDATED_WINDOW_MS: i64 = 30 * 60 * 1000;

/// The quota of a runtime's account on a node.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Quota {
    /// Whether it can take work.
    pub state: QuotaState,
    /// When the used-up windows have all reset (vendor time), if known.
    pub resets_at_ms: Option<i64>,
}

impl Quota {
    const fn of(state: QuotaState) -> Self {
        Self {
            state,
            resets_at_ms: None,
        }
    }
}

/// The quota of every runtime `snapshots` speak of, at `now` (hub clock). `clock_skew_ms` is
/// how far the node's clock, which dated the snapshots, is ahead of the hub's.
pub(crate) fn by_runtime(
    snapshots: &[RateLimitSnapshot],
    now: i64,
    clock_skew_ms: i64,
) -> BTreeMap<RuntimeId, Quota> {
    let mut windows: BTreeMap<RuntimeId, Vec<&RateLimitSnapshot>> = BTreeMap::new();
    for snapshot in snapshots {
        let of_runtime = windows.entry(snapshot.runtime.clone()).or_default();
        if is_main(snapshot) && is_current(snapshot, now, clock_skew_ms) {
            of_runtime.push(snapshot);
        }
    }
    windows
        .into_iter()
        .map(|(runtime, windows)| (runtime, evaluate(&windows)))
        .collect()
}

/// The quotas as the API shows them.
pub(crate) fn views(quotas: BTreeMap<RuntimeId, Quota>) -> Vec<QuotaView> {
    quotas
        .into_iter()
        .map(|(runtime, quota)| QuotaView {
            runtime,
            state: quota.state,
            resets_at: quota.resets_at_ms.map(ts),
        })
        .collect()
}

/// Whether the window belongs to the account's main limit. A node of protocol 1.1, and the
/// Claude Code runtime, do not say: then its name tells. Codex's other limits are named
/// `<limit>/<window>`; Claude Code's windows for all models are `five_hour` and `seven_day`.
fn is_main(window: &RateLimitSnapshot) -> bool {
    window.main.unwrap_or(match window.runtime {
        RuntimeId::ClaudeCode => {
            matches!(
                window.limit_id.as_str(),
                "five_hour" | "seven_day" | "claude"
            )
        }
        _ => !window.limit_id.contains('/'),
    })
}

/// Whether the snapshot still says something: until the window resets, or for
/// [`UNDATED_WINDOW_MS`] when it does not say when that is.
fn is_current(window: &RateLimitSnapshot, now: i64, clock_skew_ms: i64) -> bool {
    match &window.resets_at {
        Some(resets_at) => now < ms_of(resets_at),
        None => now + clock_skew_ms - ms_of(&window.observed_at) < UNDATED_WINDOW_MS,
    }
}

fn used_up(window: &RateLimitSnapshot) -> bool {
    window.status == Some(RateLimitStatus::Rejected)
        || window.used_percent.is_some_and(|percent| percent >= 100.0)
        || matches!((window.used, window.limit), (Some(used), Some(limit)) if used >= limit)
}

/// Decides from the current windows of the main limit. What concerns the whole account
/// (credits, the spending limit) is taken from the window observed last: a runtime reports
/// it with whichever window it reports.
fn evaluate(windows: &[&RateLimitSnapshot]) -> Quota {
    let latest = |says: fn(&RateLimitSnapshot) -> Option<bool>| {
        windows
            .iter()
            .filter_map(|w| says(w).map(|value| (ms_of(&w.observed_at), value)))
            .max_by_key(|(observed, _)| *observed)
            .map(|(_, value)| value)
    };
    if windows.is_empty() {
        return Quota::of(QuotaState::Unknown);
    }
    if latest(|w| w.spend_limit_reached) == Some(true) {
        // Resets with the spending limit, which has an entry of its own if its reset is
        // known; the windows' resets do not help.
        return Quota {
            state: QuotaState::Exhausted,
            resets_at_ms: windows
                .iter()
                .find(|w| w.limit_id == SPEND_LIMIT_ID)
                .and_then(|w| w.resets_at.as_ref().map(ms_of)),
        };
    }
    let full: Vec<_> = windows.iter().filter(|w| used_up(w)).collect();
    if full.is_empty() {
        return Quota::of(QuotaState::Ok);
    }
    let credits = latest(|w| w.credits.map(|c| c.has_credits || c.unlimited)) == Some(true);
    let vendor_allows = full.iter().all(|w| {
        matches!(
            w.status,
            Some(RateLimitStatus::Allowed | RateLimitStatus::AllowedWarning)
        )
    });
    let resets: Option<Vec<i64>> = full
        .iter()
        .map(|w| w.resets_at.as_ref().map(ms_of))
        .collect();
    Quota {
        state: if credits || vendor_allows {
            QuotaState::CreditsOnly
        } else {
            QuotaState::Exhausted
        },
        resets_at_ms: resets.and_then(|resets| resets.into_iter().max()),
    }
}

/// The `limitId` under which the Codex runtime reports an account's spending limit.
const SPEND_LIMIT_ID: &str = "spend";

#[cfg(test)]
mod tests {
    use colonyctl_protocol::usage::CreditsSnapshot;

    use super::*;

    const NOW: i64 = 1_798_000_000_000;
    const HOUR: i64 = 3_600_000;

    fn window(limit_id: &str, percent: f64, resets_at_ms: Option<i64>) -> RateLimitSnapshot {
        RateLimitSnapshot {
            runtime: RuntimeId::Codex,
            limit_id: limit_id.into(),
            plan: None,
            window_minutes: Some(300),
            used: None,
            limit: None,
            used_percent: Some(percent),
            resets_at: resets_at_ms.map(ts),
            observed_at: ts(NOW - 60_000),
            status: None,
            credits: None,
            spend_limit_reached: None,
            main: Some(true),
        }
    }

    fn credits(has_credits: bool) -> Option<CreditsSnapshot> {
        Some(CreditsSnapshot {
            has_credits,
            unlimited: false,
        })
    }

    fn codex(windows: &[RateLimitSnapshot]) -> Quota {
        by_runtime(windows, NOW, 0)
            .remove(&RuntimeId::Codex)
            .unwrap_or_else(|| panic!("no quota"))
    }

    #[test]
    fn a_used_up_window_blocks_until_it_resets() {
        let quota = codex(&[
            window("primary", 100.0, Some(NOW + HOUR)),
            window("secondary", 99.0, Some(NOW + 50 * HOUR)),
        ]);
        assert_eq!(quota.state, QuotaState::Exhausted);
        assert_eq!(quota.resets_at_ms, Some(NOW + HOUR));
        // Both used up: the later reset decides.
        let quota = codex(&[
            window("primary", 100.0, Some(NOW + HOUR)),
            window("secondary", 100.0, Some(NOW + 50 * HOUR)),
        ]);
        assert_eq!(quota.resets_at_ms, Some(NOW + 50 * HOUR));
        // Just below is not used up: there is no tier at 90 %.
        assert_eq!(
            codex(&[window("primary", 99.0, Some(NOW + HOUR))]).state,
            QuotaState::Ok
        );
    }

    /// A real account: 100 % used, `rate_limit_reached`, credits available, its spending
    /// limit not reached. It still runs jobs.
    #[test]
    fn credits_keep_an_account_usable() {
        let mut full = window("primary", 100.0, Some(NOW + HOUR));
        full.credits = credits(true);
        full.spend_limit_reached = Some(false);
        let quota = codex(&[full.clone()]);
        assert_eq!(quota.state, QuotaState::CreditsOnly);
        assert_eq!(quota.resets_at_ms, Some(NOW + HOUR));
        full.credits = credits(false);
        assert_eq!(codex(&[full.clone()]).state, QuotaState::Exhausted);
        // The spending limit stops an account with credits too, also below 100 %.
        full.credits = credits(true);
        full.used_percent = Some(20.0);
        full.spend_limit_reached = Some(true);
        let quota = codex(&[full.clone()]);
        assert_eq!(
            (quota.state, quota.resets_at_ms),
            (QuotaState::Exhausted, None)
        );
        let spend = window(SPEND_LIMIT_ID, 100.0, Some(NOW + 9 * HOUR));
        assert_eq!(codex(&[full, spend]).resets_at_ms, Some(NOW + 9 * HOUR));
    }

    /// Credits belong to the account: the latest report counts, on whichever window.
    #[test]
    fn the_latest_report_of_the_credits_counts() {
        let mut old = window("primary", 100.0, Some(NOW + HOUR));
        old.credits = credits(true);
        let mut new = window("secondary", 50.0, Some(NOW + HOUR));
        new.credits = credits(false);
        new.observed_at = ts(NOW);
        assert_eq!(codex(&[old, new]).state, QuotaState::Exhausted);
    }

    #[test]
    fn past_windows_do_not_count() {
        assert_eq!(
            codex(&[window("primary", 100.0, Some(NOW))]).state,
            QuotaState::Unknown
        );
        let mut undated = window("primary", 100.0, None);
        undated.observed_at = ts(NOW - UNDATED_WINDOW_MS + 1000);
        assert_eq!(codex(&[undated.clone()]).state, QuotaState::Exhausted);
        undated.observed_at = ts(NOW - UNDATED_WINDOW_MS);
        assert_eq!(codex(&[undated.clone()]).state, QuotaState::Unknown);
        // Dated by a clock an hour behind the hub's: a minute old.
        undated.observed_at = ts(NOW - HOUR - 60_000);
        let quotas = by_runtime(&[undated], NOW, -HOUR);
        assert_eq!(quotas[&RuntimeId::Codex].state, QuotaState::Exhausted);
    }

    #[test]
    fn only_the_main_limit_counts() {
        let mut other = window("other/primary", 100.0, Some(NOW + HOUR));
        other.main = Some(false);
        assert_eq!(codex(&[other.clone()]).state, QuotaState::Unknown);
        // A node of 1.1 does not say which it is.
        other.main = None;
        let mut main = window("primary", 10.0, Some(NOW + HOUR));
        main.main = None;
        assert_eq!(codex(&[other, main]).state, QuotaState::Ok);
    }

    #[test]
    fn claude_code_says_whether_requests_are_allowed() {
        let claude = |limit_id: &str, status| RateLimitSnapshot {
            runtime: RuntimeId::ClaudeCode,
            used_percent: None,
            status: Some(status),
            main: None,
            ..window(limit_id, 0.0, Some(NOW + HOUR))
        };
        let state = |snapshot| by_runtime(&[snapshot], NOW, 0)[&RuntimeId::ClaudeCode].state;
        assert_eq!(
            state(claude("five_hour", RateLimitStatus::Rejected)),
            QuotaState::Exhausted
        );
        assert_eq!(
            state(claude("five_hour", RateLimitStatus::AllowedWarning)),
            QuotaState::Ok
        );
        // One model's own window.
        assert_eq!(
            state(claude("seven_day_opus", RateLimitStatus::Rejected)),
            QuotaState::Unknown
        );
    }

    #[test]
    fn nothing_reported_is_nothing_known() {
        assert!(by_runtime(&[], NOW, 0).is_empty());
    }
}
