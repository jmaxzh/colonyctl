//! What a runtime reports about itself: installation, login and quota.

use std::path::PathBuf;

use qarig_protocol::Timestamp;
use qarig_protocol::domain::{ModelInfo, RuntimeId};
use qarig_protocol::node;
use qarig_protocol::usage::RateLimitSnapshot;

/// A runtime as detected on this node ([`crate::Runtime::detect`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimeInfo {
    /// The runtime.
    pub runtime: RuntimeId,
    /// Whether its CLI was found.
    pub installed: bool,
    /// The CLI version, if found.
    pub version: Option<String>,
    /// The CLI the node will run: the one the user actually uses (for Codex on Windows
    /// inside the Codex app package, not on `PATH`; on macOS bundled with the app).
    pub executable: Option<PathBuf>,
    /// Whether the CLI is logged in.
    pub login: LoginState,
    /// How the account is billed.
    pub billing: BillingMode,
    /// Problems found: unknown version, duplicate installations sharing configuration,
    /// an API key in the environment that switches billing.
    pub warnings: Vec<String>,
    /// The models the account can use, without hidden ones; empty when not known.
    pub models: Vec<ModelInfo>,
    /// The model of a job whose definition names none; `None`: the CLI's own setting.
    pub automatic_model: Option<String>,
}

impl RuntimeInfo {
    /// A runtime whose CLI was not found.
    pub fn not_installed(runtime: RuntimeId) -> Self {
        Self {
            runtime,
            installed: false,
            version: None,
            executable: None,
            login: LoginState::Unknown,
            billing: BillingMode::Unknown,
            warnings: Vec::new(),
            models: Vec::new(),
            automatic_model: None,
        }
    }

    /// Whether jobs can run: installed and not known to be logged out.
    pub fn is_usable(&self) -> bool {
        self.installed && self.login != LoginState::LoggedOut
    }

    /// The form sent to the hub in `node_info` and `probe_result`. The executable path
    /// stays on the node.
    pub fn to_wire(&self) -> node::RuntimeInfo {
        node::RuntimeInfo {
            runtime: self.runtime.clone(),
            installed: self.installed,
            version: self.version.clone(),
            logged_in: match self.login {
                LoginState::LoggedIn => Some(true),
                LoginState::LoggedOut => Some(false),
                LoginState::Unknown => None,
            },
            billing_mode: self.billing.as_wire().map(str::to_owned),
            warnings: self.warnings.clone(),
            capabilities: None,
            models: self.models.clone(),
            automatic_model: self.automatic_model.clone(),
        }
    }
}

/// Whether a runtime's CLI is logged in. qarig never logs in for the user.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum LoginState {
    /// Logged in.
    LoggedIn,
    /// Not logged in; jobs are rejected with `runtime_not_logged_in`.
    LoggedOut,
    /// Cannot be told without running a job.
    Unknown,
}

/// How an agent account is billed. For subscription users the real cost is quota;
/// reported costs are client-side estimates (architecture §9.7).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum BillingMode {
    /// A subscription plan (for example a ChatGPT or Claude plan).
    Subscription,
    /// Pay per use with an API key.
    Api,
    /// Unknown.
    Unknown,
}

impl BillingMode {
    /// The value of `billingMode` on the wire, `None` when unknown.
    pub fn as_wire(self) -> Option<&'static str> {
        match self {
            Self::Subscription => Some("subscription"),
            Self::Api => Some("api"),
            Self::Unknown => None,
        }
    }
}

/// An agent account's quota as seen on this node ([`crate::Runtime::quota`]). Reported in
/// heartbeats.
#[derive(Debug, Clone, PartialEq)]
pub struct QuotaSnapshot {
    /// The runtime whose account this is.
    pub runtime: RuntimeId,
    /// When it was read (node clock).
    pub observed_at: Timestamp,
    /// The account's plan, if reported.
    pub plan: Option<String>,
    /// One entry per quota window (for example a five-hour and a weekly window).
    pub windows: Vec<RateLimitSnapshot>,
    /// The vendor's answer exactly as received, for analysis.
    pub raw: serde_json::Value,
}

impl QuotaSnapshot {
    /// The highest share used across windows, in percent, if any window reports one.
    pub fn highest_used_percent(&self) -> Option<f64> {
        self.windows
            .iter()
            .filter_map(window_used_percent)
            .reduce(f64::max)
    }

    /// Whether any window is used up: at 100 percent, or refusing requests (Claude Code's
    /// `rejected` status).
    pub fn is_exhausted(&self) -> bool {
        self.highest_used_percent().is_some_and(|p| p >= 100.0)
            || self
                .windows
                .iter()
                .any(|w| w.status == Some(qarig_protocol::usage::RateLimitStatus::Rejected))
    }
}

fn window_used_percent(window: &RateLimitSnapshot) -> Option<f64> {
    window.used_percent.or(match (window.used, window.limit) {
        (Some(used), Some(limit)) if limit > 0 => Some(used as f64 * 100.0 / limit as f64),
        _ => None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn window(
        used_percent: Option<f64>,
        used: Option<u64>,
        limit: Option<u64>,
    ) -> RateLimitSnapshot {
        RateLimitSnapshot {
            runtime: RuntimeId::Codex,
            limit_id: "primary".into(),
            plan: None,
            window_minutes: Some(300),
            used,
            limit,
            used_percent,
            resets_at: None,
            observed_at: Timestamp::now(),
            status: None,
            credits: None,
            spend_limit_reached: None,
            main: None,
        }
    }

    #[test]
    fn quota_exhaustion() {
        let mut quota = QuotaSnapshot {
            runtime: RuntimeId::Codex,
            observed_at: Timestamp::now(),
            plan: Some("pro".into()),
            windows: vec![
                window(Some(42.0), None, None),
                window(None, Some(5), Some(10)),
            ],
            raw: serde_json::Value::Null,
        };
        assert_eq!(quota.highest_used_percent(), Some(50.0));
        assert!(!quota.is_exhausted());
        quota.windows.push(window(None, Some(10), Some(10)));
        assert!(quota.is_exhausted());
        quota.windows = vec![RateLimitSnapshot {
            status: Some(qarig_protocol::usage::RateLimitStatus::Rejected),
            ..window(None, None, None)
        }];
        assert!(quota.is_exhausted());
    }

    #[test]
    fn wire_form() {
        let mut info = RuntimeInfo::not_installed(RuntimeId::Codex);
        assert!(!info.is_usable());
        info.installed = true;
        info.login = LoginState::LoggedIn;
        info.billing = BillingMode::Subscription;
        let wire = info.to_wire();
        assert_eq!(wire.logged_in, Some(true));
        assert_eq!(wire.billing_mode.as_deref(), Some("subscription"));
    }
}
