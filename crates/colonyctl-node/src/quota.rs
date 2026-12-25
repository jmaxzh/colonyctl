//! The quotas of the agents' accounts (ADR 0025): read before the node connects, after every
//! attempt and every ten minutes while nothing runs, without starting a turn; in between,
//! what sessions report is merged in.

use std::collections::BTreeMap;
use std::time::Duration;

use colonyctl_protocol::node::AttemptPhase;
use colonyctl_protocol::usage::RateLimitSnapshot;
use colonyctl_runtimes::LoginState;
use tokio::sync::watch;
use tokio::time::Instant;

use crate::connection::stopped;
use crate::context::Context;
use crate::executor::Executor;

/// How long reading one account's quota may take. A node does not connect before the first
/// reading is done or given up.
const READ_TIMEOUT: Duration = Duration::from_secs(15);

/// How often quotas are read while no attempt runs.
const IDLE_INTERVAL: Duration = Duration::from_secs(10 * 60);

/// How long a reading may go on when the node stops. Reading starts the agent's program:
/// given up at once, the program could still run, and use its files, after the node ended.
const STOP_GRACE: Duration = Duration::from_secs(3);

/// The latest snapshot of every window, by runtime and `limitId`.
pub(crate) type RateLimits = BTreeMap<(String, String), RateLimitSnapshot>;

/// Reads the quota of every installed runtime whose account is not logged out. A runtime
/// that does not answer keeps what is known.
pub(crate) async fn refresh(ctx: &Context) {
    for info in ctx.detected() {
        if !info.installed
            || info.login == LoginState::LoggedOut
            || !ctx.config.policy.allows_runtime(&info.runtime)
        {
            continue;
        }
        let Some(runtime) = ctx.runtimes.get(&info.runtime) else {
            continue;
        };
        match tokio::time::timeout(READ_TIMEOUT, runtime.quota()).await {
            Ok(Some(quota)) => ctx.set_rate_limits(&info.runtime, quota.windows),
            Ok(None) => {}
            Err(_) => {
                tracing::warn!(runtime = %info.runtime, "reading the account's quota took too long");
            }
        }
    }
}

/// [`refresh`], given up [`STOP_GRACE`] after `shutdown` turns true. Returns whether the node
/// goes on.
pub(crate) async fn refresh_unless_stopped(
    ctx: &Context,
    shutdown: &mut watch::Receiver<bool>,
) -> bool {
    let given_up = async {
        stopped(shutdown).await;
        tokio::time::sleep(STOP_GRACE).await;
    };
    tokio::select! {
        () = refresh(ctx) => {}
        () = given_up => {}
    }
    !*shutdown.borrow()
}

/// Reads the quotas again after every attempt and every [`IDLE_INTERVAL`] while none runs,
/// and lets the hub know at once, until `shutdown` turns true.
pub(crate) async fn keep_fresh(
    ctx: &Context,
    executor: &Executor,
    shutdown: &mut watch::Receiver<bool>,
) {
    let mut due = Instant::now() + IDLE_INTERVAL;
    loop {
        let ended = tokio::select! {
            () = ctx.attempt_ended.notified() => true,
            () = tokio::time::sleep_until(due) => false,
            () = stopped(shutdown) => return,
        };
        due = Instant::now() + IDLE_INTERVAL;
        // A running session reports its account's quota itself.
        let idle = || {
            executor
                .running()
                .iter()
                .all(|attempt| attempt.phase == AttemptPhase::Ended)
        };
        if ended || idle() {
            if !refresh_unless_stopped(ctx, shutdown).await {
                return;
            }
            ctx.heartbeat_due.notify_one();
        }
    }
}

/// Merges `new` into `known` and returns the merged snapshot. What concerns the account
/// (plan, credits, spending limit) or the window as such stays when `new` does not say it;
/// credits and the spending limit that `new` does say also replace those of the other windows
/// of the same limit, which are the same account's. How much is used is always `new`'s.
pub(crate) fn merge(known: &mut RateLimits, mut new: RateLimitSnapshot) -> RateLimitSnapshot {
    let runtime = new.runtime.to_string();
    let limit = |limit_id: &str| limit_id.rsplit_once('/').map(|(limit, _)| limit.to_owned());
    let of_limit = limit(&new.limit_id);
    for ((_, id), other) in known
        .iter_mut()
        .filter(|((of, id), _)| *of == runtime && limit(id) == of_limit)
    {
        if *id == new.limit_id {
            new.plan = new.plan.take().or(other.plan.clone());
            new.window_minutes = new.window_minutes.or(other.window_minutes);
            new.main = new.main.or(other.main);
            // A reset that has passed belongs to the window before this one.
            new.resets_at = new
                .resets_at
                .or(other.resets_at.filter(|at| *at > new.observed_at));
        }
        match new.credits {
            Some(credits) => other.credits = Some(credits),
            None => new.credits = other.credits,
        }
        match new.spend_limit_reached {
            Some(reached) => other.spend_limit_reached = Some(reached),
            None => new.spend_limit_reached = other.spend_limit_reached,
        }
    }
    known.insert((runtime, new.limit_id.clone()), new.clone());
    new
}

#[cfg(test)]
mod tests {
    use colonyctl_protocol::Timestamp;
    use colonyctl_protocol::domain::RuntimeId;
    use colonyctl_protocol::usage::CreditsSnapshot;

    use super::*;

    fn at(seconds: i64) -> Timestamp {
        Timestamp::from_unix_millis(seconds * 1000).unwrap_or_else(|e| panic!("{e}"))
    }

    fn window(limit_id: &str, percent: f64, observed: i64) -> RateLimitSnapshot {
        RateLimitSnapshot {
            runtime: RuntimeId::Codex,
            limit_id: limit_id.into(),
            plan: None,
            window_minutes: None,
            used: None,
            limit: None,
            used_percent: Some(percent),
            resets_at: None,
            observed_at: at(observed),
            status: None,
            credits: None,
            spend_limit_reached: None,
            main: None,
        }
    }

    fn credits(has_credits: bool) -> Option<CreditsSnapshot> {
        Some(CreditsSnapshot {
            has_credits,
            unlimited: false,
        })
    }

    /// A sparse update changes what it says and nothing else.
    #[test]
    fn a_sparse_update_is_merged() {
        let mut known = RateLimits::new();
        let full = RateLimitSnapshot {
            plan: Some("pro".into()),
            window_minutes: Some(300),
            resets_at: Some(at(5000)),
            credits: credits(true),
            spend_limit_reached: Some(false),
            main: Some(true),
            ..window("primary", 99.0, 1000)
        };
        assert_eq!(merge(&mut known, full.clone()), full);
        let merged = merge(&mut known, window("primary", 100.0, 2000));
        assert_eq!(
            merged,
            RateLimitSnapshot {
                used_percent: Some(100.0),
                observed_at: at(2000),
                ..full
            }
        );
        assert_eq!(known.values().next(), Some(&merged));
        // The window it knew has reset meanwhile.
        let later = merge(&mut known, window("primary", 1.0, 6000));
        assert_eq!((later.resets_at, later.credits), (None, credits(true)));
    }

    /// Credits are the account's: they change on every window of the limit, not on another
    /// limit's.
    #[test]
    fn credits_change_on_every_window_of_the_limit() {
        let mut known = RateLimits::new();
        for id in ["primary", "secondary", "other/primary"] {
            let snapshot = RateLimitSnapshot {
                credits: credits(true),
                ..window(id, 50.0, 1000)
            };
            merge(&mut known, snapshot);
        }
        merge(
            &mut known,
            RateLimitSnapshot {
                credits: credits(false),
                ..window("secondary", 100.0, 2000)
            },
        );
        let merged = merge(&mut known, window("primary", 60.0, 3000));
        assert_eq!(merged.credits, credits(false));
        let other = &known[&("codex".to_owned(), "other/primary".to_owned())];
        assert_eq!(other.credits, credits(true));
    }
}
