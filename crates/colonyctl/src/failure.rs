//! A failed command or MCP tool call, carried as the API error the CLI prints and the MCP
//! server returns (`docs/api.md` §4, §7, §8).

use std::fmt;

use colonyctl_protocol::api::{ApiError, ErrorDetail};
use serde_json::Value;

/// A failure: the [`ApiError`] that describes it and, when it came from the hub, the body
/// exactly as the hub sent it (so that fields and codes this version does not know are
/// passed on unchanged).
#[derive(Debug, Clone)]
pub struct Failure {
    /// The error.
    pub error: ApiError,
    /// The hub's response body, if the error came from the hub.
    pub raw: Option<Value>,
    /// Whether the connection to the API was established and then lost before the
    /// answer (the hub may be restarting), as opposed to no connection at all.
    pub connection_lost: bool,
}

impl Failure {
    /// A failure produced locally (not by the hub).
    pub fn new(detail: ErrorDetail, message: impl Into<String>) -> Self {
        Self {
            error: ApiError::new(detail, message),
            raw: None,
            connection_lost: false,
        }
    }

    /// `internal`: an unexpected local error.
    pub fn internal(message: impl Into<String>) -> Self {
        Self::new(ErrorDetail::Internal, message)
    }

    /// `invalid_request`, naming the offending field if there is one.
    pub fn invalid(field: Option<&str>, message: impl Into<String>) -> Self {
        Self::new(
            ErrorDetail::InvalidRequest {
                field: field.map(str::to_owned),
            },
            message,
        )
    }

    /// `hub_unreachable`: the API could not be reached.
    pub fn unreachable(message: impl Into<String>) -> Self {
        Self::new(ErrorDetail::HubUnreachable, message)
    }

    /// `hub_unverified`: what answers at `base` could not prove that it is the hub of this
    /// data directory (`why`), so the API token was not sent.
    pub fn unverified(base: &str, why: &str) -> Self {
        Self::new(
            ErrorDetail::HubUnverified,
            format!(
                "what answers at {base} could not prove that it is the hub of this data \
                 directory ({why}), so the API token was not sent. Another program, possibly \
                 of another user of this machine, may be listening on the API port while the \
                 hub is not running, or the hub is older than this colonyctl. If the token \
                 may have leaked: stop the hub, delete `api-token` in the data directory, and \
                 start the hub again with `colonyctl up`, which creates a new token."
            ),
        )
    }

    /// `dispatch_inside_job`: the caller runs inside a job.
    pub fn inside_job(job: &str) -> Self {
        Self::new(
            ErrorDetail::DispatchInsideJob,
            format!(
                "refusing to dispatch from inside job {job} (COLONYCTL_JOB_ID is set); \
                 agents do not dispatch jobs"
            ),
        )
    }

    /// The exit code of a `colonyctl` command that failed this way (`docs/api.md` §8).
    pub fn exit_code(&self) -> u8 {
        self.error.detail.cli_exit_code()
    }

    /// The error as JSON: the hub's body if it came from the hub, otherwise the
    /// serialised [`ApiError`].
    pub fn to_json(&self) -> Value {
        match &self.raw {
            Some(raw) => raw.clone(),
            None => serde_json::to_value(&self.error).unwrap_or_else(
                |_| serde_json::json!({"code": "internal", "message": self.error.message}),
            ),
        }
    }

    /// The machine-readable code as written on the wire (`not_found`, ...).
    pub fn code(&self) -> String {
        self.to_json()
            .get("code")
            .and_then(Value::as_str)
            .unwrap_or("other")
            .to_owned()
    }
}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} ({})", self.error.message, self.code())
    }
}

impl From<anyhow::Error> for Failure {
    fn from(error: anyhow::Error) -> Self {
        Self::internal(format!("{error:#}"))
    }
}
