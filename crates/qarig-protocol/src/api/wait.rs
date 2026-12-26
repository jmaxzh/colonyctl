use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use ts_rs::TS;

use super::message::QuestionView;
use super::views::{JobView, WaitingFor};
use crate::Timestamp;
use crate::ids::{JobId, TaskId};

/// The longest a single wait may last, in seconds. Codex's default MCP tool timeout is
/// 300 s; longer waits are done by calling again or by `qarig wait --any` in the
/// background.
pub const MAX_WAIT_TIMEOUT_S: u32 = 280;

/// `POST /api/v1/wait`: wait until jobs finish.
///
/// To keep waiting after a response, pass its `pending` ids as `jobs`. `task` is for the
/// first call only: it means the task's jobs that are unfinished when the request
/// arrives, so a job that finishes between two calls would not be in the next call's set.
/// An empty set returns at once with nothing finished or pending.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WaitRequest {
    /// The jobs to wait for. Exactly one of `jobs` (non-empty) and `task` is given.
    #[serde(default)]
    pub jobs: Vec<JobId>,
    /// Wait for the jobs of this task that are unfinished when the request arrives. Use it
    /// for the first call only; continue with `jobs` set to the response's `pending`.
    #[serde(default)]
    pub task: Option<TaskId>,
    /// Return when any or when all of them have finished.
    #[serde(default)]
    pub mode: WaitMode,
    /// Also return when a job needs attention: its agent asks something, it has been quiet for
    /// long, or its node went away. Give 0 first, then each time the `attentionCursor` of the
    /// previous response, so that nothing wakes you twice. `null` (the default): only return
    /// for finished jobs.
    #[serde(default)]
    pub attention: Option<u64>,
    /// How long to wait at most, in seconds (1 to 280).
    #[schemars(range(min = 1, max = 280))]
    pub timeout_s: u32,
}

/// When a wait returns.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "snake_case")]
pub enum WaitMode {
    /// As soon as at least one of the jobs has finished (immediately if one already has).
    #[default]
    Any,
    /// When all of them have finished.
    All,
}

/// A malformed [`WaitRequest`].
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum WaitRequestError {
    /// Neither or both of `jobs` and `task`.
    #[error("give exactly one of `jobs` (non-empty) and `task`")]
    Target,
    /// `timeoutS` is 0 or above [`MAX_WAIT_TIMEOUT_S`].
    #[error("`timeoutS` must be between 1 and {MAX_WAIT_TIMEOUT_S}")]
    Timeout,
}

impl WaitRequest {
    /// Checks the target and the timeout.
    pub fn validate(&self) -> Result<(), WaitRequestError> {
        if self.jobs.is_empty() == self.task.is_none() {
            return Err(WaitRequestError::Target);
        }
        if self.timeout_s == 0 || self.timeout_s > MAX_WAIT_TIMEOUT_S {
            return Err(WaitRequestError::Timeout);
        }
        Ok(())
    }
}

/// The answer to a wait. With an empty set of jobs (a `task` without unfinished jobs):
/// `finished` and `pending` empty, `timedOut` false, `retryAfterS` null.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
pub struct WaitResponse {
    /// The awaited jobs that have finished.
    pub finished: Vec<JobView>,
    /// The awaited jobs that have not. Pass them as `jobs` to keep waiting.
    pub pending: Vec<JobId>,
    /// Whether the wait ended because the timeout expired.
    pub timed_out: bool,
    /// When `pending` is not empty: how many seconds to wait before calling again.
    pub retry_after_s: Option<u32>,
    /// What awaited jobs need attention for now, if `attention` was given: also what an earlier
    /// response said and still holds.
    #[serde(default)]
    pub attention: Vec<AttentionView>,
    /// Pass it as `attention` in the next call.
    #[serde(default)]
    pub attention_cursor: u64,
}

/// Why a running job needs whoever dispatched it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
pub struct AttentionView {
    /// The job.
    pub job: JobId,
    /// Why.
    pub kind: AttentionKind,
    /// Since when (hub clock).
    pub at: Timestamp,
    /// The question, for `question`.
    pub question: Option<QuestionView>,
    /// What it waits for, for `person_needed`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub waiting_for: Option<WaitingFor>,
}

/// Why a job needs attention.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "snake_case")]
pub enum AttentionKind {
    /// Its agent waits for an answer.
    Question,
    /// Its agent has done nothing for long (`[hub] quiet_after_s`); it may be stuck.
    Quiet,
    /// Its node has been offline for a minute or more.
    Offline,
    /// It is queued until somebody does something at the machine: `waitingFor` says what. It
    /// starts by itself afterwards. Tell the user, and go on waiting.
    PersonNeeded,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validation() {
        let ok = WaitRequest {
            jobs: vec![JobId::new(1)],
            task: None,
            mode: WaitMode::Any,
            attention: None,
            timeout_s: 280,
        };
        assert_eq!(ok.validate(), Ok(()));
        let both = WaitRequest {
            task: Some(TaskId::new("t")),
            ..ok.clone()
        };
        assert_eq!(both.validate(), Err(WaitRequestError::Target));
        let too_long = WaitRequest {
            timeout_s: 281,
            ..ok
        };
        assert_eq!(too_long.validate(), Err(WaitRequestError::Timeout));
    }
}
