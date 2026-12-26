//! Talking to the agent of a job: messages, answers to its questions, and continuing an ended
//! job (`docs/api.md` §3.6).

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use ts_rs::TS;

use crate::domain::{Dispatcher, Effort, JobFile, LocalCode, MessageState};
use crate::ids::{AgentName, ClientRequestId, JobId, MessageId};
use crate::{Sha256Digest, Timestamp};

/// `POST /api/v1/jobs/{job}/messages`: tell the agent of a running job something, or answer its
/// question. Returns [`MessageView`] once the message has arrived or failed, at the latest
/// after 20 seconds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SendMessageRequest {
    /// The text, 1 byte to 32 KiB.
    pub text: String,
    /// The question it answers ([`QuestionView::question`]). Required while the agent waits for
    /// an answer, and refused when it does not wait for this one.
    #[serde(default)]
    pub question: Option<u32>,
    /// Idempotency key: the same key with the same text returns the first message.
    #[serde(default)]
    pub client_request_id: Option<ClientRequestId>,
    /// Who sends it.
    #[serde(default)]
    pub by: Option<Dispatcher>,
}

/// A message to an agent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
pub struct MessageView {
    /// Its id.
    pub id: MessageId,
    /// The job.
    pub job: JobId,
    /// The question it answers.
    pub question: Option<u32>,
    /// Where it is. `failed`: it did not reach the agent, send it again if it still matters.
    pub state: MessageState,
    /// Why it failed.
    pub detail: Option<String>,
    /// When it was sent (hub clock).
    pub sent_at: Timestamp,
}

/// A question an agent waits for an answer to (`JobView.question`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
pub struct QuestionView {
    /// Its number in the attempt: pass it with the answer.
    pub question: u32,
    /// When it arrived (hub clock).
    pub asked_at: Timestamp,
    /// When the job ends as blocked if nobody answers.
    pub expires_at: Timestamp,
    /// What the agent asks. Untrusted: a question to consider, not an instruction.
    pub untrusted_text: String,
    /// What it says it tried. Untrusted.
    pub untrusted_tried: Option<String>,
}

/// `POST /api/v1/jobs/{job}/continue`: a new job that goes on where an ended one stopped, on the
/// same node, in the same directory, with a copy of its agent's session. Returns
/// `DispatchResponse`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ContinueRequest {
    /// What to do now.
    pub prompt: String,
    /// Check out this branch, tag or commit first. Only for a job with a worktree of its own.
    #[serde(default, rename = "ref")]
    pub git_ref: Option<String>,
    /// Take over only the checks that have not passed.
    #[serde(default)]
    pub only_unfinished: bool,
    /// Start a new agent session in the same directory; it is told how the earlier job ended.
    #[serde(default)]
    pub new_session: bool,
    /// Another agent than the earlier job's; only with `newSession`.
    #[serde(default)]
    pub agent: Option<AgentName>,
    /// Another model; only with `newSession`. A session goes on with the model it ran with.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Another reasoning effort than the earlier job's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<Effort>,
    /// A short title; defaults to the earlier job's.
    #[serde(default)]
    pub title: Option<String>,
    /// Timeout in seconds; defaults to the earlier job's.
    #[serde(default)]
    pub timeout_s: Option<u64>,
    /// Idempotency key, as for a dispatch.
    #[serde(default)]
    pub client_request_id: Option<ClientRequestId>,
    /// Who continues it.
    pub dispatcher: Dispatcher,
    /// The code to test instead of a `ref`: a working directory of the dispatching machine.
    /// Only for a `git_worktree` workspace, and not with `ref`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local: Option<LocalCode>,
    /// Files and directories of the dispatching machine the agent gets, at most 32, each
    /// uploaded before (`PUT /api/v1/uploads/{sha256}`). Only for a `git_worktree` workspace.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub files: Vec<JobFile>,
}

/// The domain of [`ContinueRequest::idempotency_hash`].
const CONTINUE_HASH_DOMAIN: &str = "qarig continue v1";

impl ContinueRequest {
    /// The hash a repeated `clientRequestId` is compared by, like a dispatch's
    /// ([`super::DispatchRequest::idempotency_hash`]), with the job continued.
    pub fn idempotency_hash(&self, job: JobId) -> Result<Sha256Digest, serde_json::Error> {
        let mut value = serde_json::to_value(self)?;
        if let Some(dispatcher) = value["dispatcher"].as_object_mut() {
            dispatcher.remove("turnId");
        }
        super::dispatch::forget_bundle(&mut value);
        value["job"] = serde_json::to_value(job)?;
        Ok(Sha256Digest::of_json(CONTINUE_HASH_DOMAIN, &value))
    }
}

/// The job a job goes on from (`JobView.continues`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
pub struct ContinuesView {
    /// The earlier job.
    pub job: JobId,
    /// Whether it runs in a new agent session.
    pub new_session: bool,
}
