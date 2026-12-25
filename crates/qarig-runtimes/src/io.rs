//! Where a running session's output goes: [`SessionIo`].
//!
//! A session sends [`SessionEvent`]s to the node through an [`EventSink`]. The node
//! turns them into node protocol events (assigning step numbers, cutting long text,
//! masking secrets) and commits them to its outbox. Separately, every line read from or
//! written to the agent goes into the [`RawArchive`], and steps point into it.

use std::path::PathBuf;
use std::process::ExitStatus;

use qarig_protocol::Timestamp;
use qarig_protocol::domain::VerdictReport;
use qarig_protocol::ids::{AttemptNo, SessionId, TurnId};
use qarig_protocol::node::limits::{
    MAX_EVENT_TEXT_BYTES, MAX_PATH_BYTES, MAX_PLAN_ENTRIES, MAX_PLAN_ENTRY_BYTES,
    MAX_RAW_USAGE_BYTES,
};
use qarig_protocol::node::{ActiveMcpServer, ExitInfo, NoticeLevel, ProcessEnd, ProcessIdentity};
use qarig_protocol::steps::{MAX_STEP_TEXT_BYTES, RawSpan, Step, StepPayload, truncate_text};
use qarig_protocol::usage::{CumulativeUsage, RateLimitSnapshot, UsageRecord};
use serde_json::{Map, Value};
use tokio::sync::mpsc;

use crate::RuntimeError;
use crate::approval::ApprovalPolicy;
use crate::archive::RawArchive;
use crate::info::BillingMode;
use crate::redact::Redactor;

/// What a session is given to report through.
#[derive(Debug, Clone)]
pub struct SessionIo {
    /// Where events go.
    pub events: EventSink,
    /// The attempt's raw archive.
    pub archive: RawArchive,
    /// How the session answers approval requests and questions.
    pub approvals: ApprovalPolicy,
    /// Known secret values, masked in everything that leaves the node. The archive
    /// masks with the same set.
    pub redactor: Redactor,
}

/// Something a session reports. Sent in the order it happened.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub enum SessionEvent {
    /// The agent process was spawned. Sent immediately after spawning and before
    /// talking to the agent, so the node can record the process in its launch record
    /// (at most once per attempt, ADR 0015).
    Spawned {
        /// The root process.
        process: ProcessIdentity,
    },
    /// The agent session is established (Codex: `thread/start` answered).
    SessionStarted {
        /// The agent's session id.
        session_id: SessionId,
        /// The CLI version the agent reported, if any.
        runtime_version: Option<String>,
        /// The agent's native transcript (Codex: the rollout file), if known.
        transcript: Option<PathBuf>,
    },
    /// What the runtime learnt about its session: the CLI version, the model that serves
    /// it, the billing mode, the account and the agent's report of what it loaded. Sent
    /// once the runtime knows (Codex: after `mcpServerStatus/list` while starting;
    /// Claude Code: with its `system/init` message), possibly more than once: later
    /// fields that are set replace earlier ones. The node turns it into `session_info`
    /// with the environment fingerprint.
    SessionInfo(SessionDetails),
    /// A step.
    Step(StepDraft),
    /// Usage of one API request.
    Usage(UsageRecord),
    /// Cumulative usage totals, for reconciliation.
    UsageTotals(CumulativeUsage),
    /// A quota snapshot observed during the session.
    RateLimit(RateLimitSnapshot),
    /// The agent's verdict, when the definition asks for one; sent at the end of the
    /// turn that produced it.
    Verdict(VerdictOutcome),
    /// The agent has read a message written with [`crate::AgentSession::steer`].
    MessageRead {
        /// The message's id.
        id: String,
    },
    /// The agent started a turn by itself, for a message that arrived when its turn was over.
    TurnResumed,
    /// A turn ended.
    TurnEnded(TurnEnd),
    /// A warning or note (for example an unknown CLI version or an unparsable line).
    Notice(Notice),
    /// The agent process exited on its own. The node then calls
    /// [`crate::AgentSession::dispose`] to make sure the whole tree is gone.
    Exited {
        /// How it ended.
        exit: ExitInfo,
    },
}

/// What a runtime learnt about its agent session ([`SessionEvent::SessionInfo`]). Fields
/// the runtime does not know stay `None`.
#[derive(Clone, Default, PartialEq)]
#[non_exhaustive]
pub struct SessionDetails {
    /// The agent CLI's version.
    pub cli_version: Option<String>,
    /// The model that serves the session, as the agent reports it.
    pub model: Option<String>,
    /// How the agent account is billed.
    pub billing: Option<BillingMode>,
    /// The agent account's id, as the agent reports it. It never leaves the node: the
    /// node sends `HMAC-SHA256(welcome.accountHmacKey, id)` instead, and `Debug` does not
    /// show it.
    pub account_id: Option<String>,
    /// The MCP servers the agent reports active, with their status.
    pub active_mcp: Option<Vec<ActiveMcpServer>>,
    /// What the agent says it loaded, as names, statuses and hashes, never file contents
    /// or secrets (Codex: its MCP servers from `mcpServerStatus/list` and a digest of its
    /// effective configuration; Claude Code: its `system/init` message's tools, MCP
    /// servers, plugins, skills, subagents, model, permission mode, output style, API key
    /// source and version). It becomes the `report` part of the environment fingerprint.
    pub report: Option<Map<String, Value>>,
}

impl SessionDetails {
    /// Takes the fields `later` sets, keeping the others.
    pub fn merge(&mut self, later: SessionDetails) {
        fn take<T>(into: &mut Option<T>, from: Option<T>) {
            if from.is_some() {
                *into = from;
            }
        }
        take(&mut self.cli_version, later.cli_version);
        take(&mut self.model, later.model);
        take(&mut self.billing, later.billing);
        take(&mut self.account_id, later.account_id);
        take(&mut self.active_mcp, later.active_mcp);
        take(&mut self.report, later.report);
    }
}

impl std::fmt::Debug for SessionDetails {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SessionDetails")
            .field("cli_version", &self.cli_version)
            .field("model", &self.model)
            .field("billing", &self.billing)
            .field("account_id", &self.account_id.as_ref().map(|_| "<hidden>"))
            .field("active_mcp", &self.active_mcp)
            .field("report", &self.report)
            .finish()
    }
}

/// A step before the node gives it its number.
#[derive(Debug, Clone, PartialEq)]
pub struct StepDraft {
    /// When the node received the underlying output (node clock).
    pub node_time: Timestamp,
    /// The archive record(s) it came from; `None` for steps the node creates itself.
    pub source: Option<RawSpan>,
    /// The parser that produced it, for example `codex-app-server/1`.
    pub parser_version: String,
    /// The vendor's turn id, if known.
    pub turn_id: Option<TurnId>,
    /// The tool call of the subagent whose step this is (Claude Code's
    /// `parent_tool_use_id`), if any; `parentCallId` on the wire (protocol 1.1).
    pub parent_call_id: Option<String>,
    /// What happened.
    pub payload: StepPayload,
}

impl StepDraft {
    /// The protocol step with its attempt and number: known secrets masked in every
    /// string of the payload (by structure, [`Redactor::redact_json`]), then text cut to
    /// [`MAX_STEP_TEXT_BYTES`], paths to [`MAX_PATH_BYTES`] and plans to
    /// [`MAX_PLAN_ENTRIES`] entries of [`MAX_PLAN_ENTRY_BYTES`].
    pub fn into_step(self, attempt: AttemptNo, seq: u64, redactor: &Redactor) -> Step {
        let (payload, mut truncated) = limit_payload(self.payload, redactor);
        Step {
            attempt,
            seq,
            node_time: self.node_time,
            source: self.source,
            parser_version: self.parser_version,
            truncated,
            turn_id: self.turn_id,
            parent_call_id: self.parent_call_id.map(|mut id| {
                cut(&mut id, MAX_STEP_ID_BYTES, &mut truncated);
                id
            }),
            payload,
        }
    }
}

/// The longest identifier-like string a step carries (call ids, server names, codes,
/// lifecycle event names).
const MAX_STEP_ID_BYTES: usize = 256;

fn cut(text: &mut String, max: usize, truncated: &mut bool) {
    let (kept, was_cut) = truncate_text(text, max);
    if was_cut {
        *text = kept.to_owned();
        *truncated = true;
    }
}

fn cut_opt(text: &mut Option<String>, max: usize, truncated: &mut bool) {
    if let Some(text) = text {
        cut(text, max, truncated);
    }
}

/// Masks every string in the payload. A payload that cannot be masked this way (which
/// the types rule out) is withheld rather than sent unmasked.
fn redact_payload(payload: StepPayload, redactor: &Redactor) -> StepPayload {
    if redactor.is_empty() {
        return payload;
    }
    serde_json::to_value(&payload)
        .ok()
        .and_then(|mut value| {
            redactor.redact_json(&mut value);
            serde_json::from_value(value).ok()
        })
        .unwrap_or_else(|| StepPayload::Error {
            message: "a step could not be masked and was withheld".to_owned(),
            code: Some("redaction_failed".to_owned()),
        })
}

fn limit_payload(payload: StepPayload, redactor: &Redactor) -> (StepPayload, bool) {
    let mut payload = redact_payload(payload, redactor);
    let mut truncated = false;
    let t = &mut truncated;
    match &mut payload {
        StepPayload::Thinking { text } => cut(text, MAX_STEP_TEXT_BYTES, t),
        StepPayload::Message { markdown } => cut(markdown, MAX_STEP_TEXT_BYTES, t),
        StepPayload::ToolCall {
            call_id,
            title,
            input,
            mcp_server,
            ..
        } => {
            cut(call_id, MAX_STEP_ID_BYTES, t);
            cut(title, MAX_STEP_TEXT_BYTES, t);
            cut_opt(mcp_server, MAX_STEP_ID_BYTES, t);
            let json = input.to_string();
            if json.len() > MAX_STEP_TEXT_BYTES {
                // A cut input is kept as text.
                let (kept, _) = truncate_text(&json, MAX_STEP_TEXT_BYTES);
                *input = serde_json::Value::String(kept.to_owned());
                *t = true;
            }
        }
        StepPayload::ToolResult {
            call_id, output, ..
        } => {
            cut(call_id, MAX_STEP_ID_BYTES, t);
            cut(output, MAX_STEP_TEXT_BYTES, t);
        }
        StepPayload::FileChange {
            path,
            previous_path,
            ..
        } => {
            cut(path, MAX_PATH_BYTES, t);
            cut_opt(previous_path, MAX_PATH_BYTES, t);
        }
        StepPayload::Plan { entries } => {
            if entries.len() > MAX_PLAN_ENTRIES {
                entries.truncate(MAX_PLAN_ENTRIES);
                *t = true;
            }
            for entry in entries {
                cut(&mut entry.content, MAX_PLAN_ENTRY_BYTES, t);
            }
        }
        StepPayload::Usage { model, .. } => cut_opt(model, MAX_STEP_ID_BYTES, t),
        StepPayload::Error { message, code } => {
            cut(message, MAX_STEP_TEXT_BYTES, t);
            cut_opt(code, MAX_STEP_ID_BYTES, t);
        }
        StepPayload::Lifecycle { event, text } => {
            cut(event, MAX_STEP_ID_BYTES, t);
            cut_opt(text, MAX_STEP_TEXT_BYTES, t);
        }
        _ => {}
    }
    (payload, truncated)
}

/// Free text of a lifecycle or notice event (verdict summary, error, rejection detail,
/// notice message, turn error) as it may leave the node: known secrets masked and cut to
/// [`MAX_EVENT_TEXT_BYTES`]. Returns the text and whether it was cut.
pub fn limit_event_text(text: &str, redactor: &Redactor) -> (String, bool) {
    let masked = redactor.redact_str(text);
    let (kept, was_cut) = truncate_text(&masked, MAX_EVENT_TEXT_BYTES);
    (kept.to_owned(), was_cut)
}

/// A vendor's raw usage object as it may leave the node: known secrets masked, and an
/// object larger than [`MAX_RAW_USAGE_BYTES`] serialised replaced by
/// `{"truncatedBytes": <size>}` (the raw archive keeps the original).
pub fn limit_raw_usage(mut value: serde_json::Value, redactor: &Redactor) -> serde_json::Value {
    redactor.redact_json(&mut value);
    let size = value.to_string().len();
    if size > MAX_RAW_USAGE_BYTES {
        serde_json::json!({ "truncatedBytes": size })
    } else {
        value
    }
}

/// The JSON Schema of the verdict report ([`VerdictReport`]) every runtime asks for when
/// a definition wants a structured verdict (Codex `outputSchema`, Claude Code
/// `--json-schema`): every property required, no others allowed.
pub fn verdict_schema() -> serde_json::Value {
    serde_json::json!({
        "type": "object",
        "properties": {
            "verdict": { "type": "string", "enum": ["passed", "failed", "blocked"] },
            "summary": { "type": "string" }
        },
        "required": ["verdict", "summary"],
        "additionalProperties": false
    })
}

/// How the agent reported its verdict.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum VerdictOutcome {
    /// A well-formed report. Its summary is untrusted text.
    Reported(VerdictReport),
    /// The turn ended without a report. The verdict stays empty; the job does not fail.
    Missing,
    /// A report that does not match the format. The verdict stays empty.
    Malformed {
        /// What was wrong.
        detail: String,
    },
}

impl VerdictOutcome {
    /// Parses the agent's final message as a [`VerdictReport`].
    pub fn parse(final_message: Option<&str>) -> Self {
        match final_message.map(str::trim) {
            None | Some("") => Self::Missing,
            Some(text) => match serde_json::from_str::<VerdictReport>(text) {
                Ok(report) => Self::Reported(report),
                Err(e) => Self::Malformed {
                    detail: e.to_string(),
                },
            },
        }
    }

    /// The report, if there is one.
    pub fn report(&self) -> Option<&VerdictReport> {
        match self {
            Self::Reported(report) => Some(report),
            _ => None,
        }
    }
}

/// A turn ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TurnEnd {
    /// The vendor's turn id, if any.
    pub turn_id: Option<TurnId>,
    /// How it ended.
    pub status: TurnStatus,
    /// The agent's error message, for failed turns. Untrusted text.
    pub error: Option<String>,
}

/// How a turn ended. The node derives the attempt's outcome from it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum TurnStatus {
    /// The agent finished the turn (outcome `completed`).
    Completed,
    /// The turn was interrupted (outcome `stopped` or `timeout`, depending on why).
    Interrupted,
    /// The turn failed (outcome `agent_error`).
    Failed,
    /// The account ran out of quota (outcome `quota_exhausted`).
    QuotaExhausted,
    /// The runtime ended the turn because the agent does not run as the job asked, which
    /// it could only tell after the start (Claude Code's `system/init` reports another
    /// permission mode or an MCP server that is not the job's): outcome `infra_error`.
    IsolationFailed,
}

/// A warning or note from a session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Notice {
    /// How serious.
    pub level: NoticeLevel,
    /// A machine-readable code, for example `unknown_cli_version` or `unparsable_line`.
    pub code: String,
    /// A message for people.
    pub message: String,
}

/// How a disposed session's process ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionExit {
    /// The root process's end, as reported in `job_finished`.
    pub exit: ExitInfo,
}

/// Converts a process exit status to the protocol's [`ExitInfo`].
pub fn exit_info(status: ExitStatus, end: ProcessEnd) -> ExitInfo {
    #[cfg(unix)]
    let signal = {
        use std::os::unix::process::ExitStatusExt;
        status.signal().map(signal_name)
    };
    #[cfg(not(unix))]
    let signal = None;
    ExitInfo {
        code: status.code().map(i64::from),
        signal,
        end,
    }
}

#[cfg(unix)]
fn signal_name(signal: i32) -> String {
    match signal {
        1 => "SIGHUP".to_owned(),
        2 => "SIGINT".to_owned(),
        6 => "SIGABRT".to_owned(),
        9 => "SIGKILL".to_owned(),
        11 => "SIGSEGV".to_owned(),
        13 => "SIGPIPE".to_owned(),
        15 => "SIGTERM".to_owned(),
        other => format!("signal {other}"),
    }
}

/// Converts a platform process identity to the protocol's.
pub fn process_identity(identity: qarig_platform::ProcessIdentity) -> ProcessIdentity {
    ProcessIdentity {
        pid: identity.pid,
        start_time: identity.start_time,
    }
}

/// The sending side of a session's event channel.
#[derive(Debug, Clone)]
pub struct EventSink {
    sender: mpsc::Sender<SessionEvent>,
}

impl EventSink {
    /// A bounded channel: the sink for the session and the receiver for the node. When
    /// the node falls behind, the session waits (and with it, reading the agent's output).
    pub fn channel(capacity: usize) -> (Self, mpsc::Receiver<SessionEvent>) {
        let (sender, receiver) = mpsc::channel(capacity.max(1));
        (Self { sender }, receiver)
    }

    /// Sends an event. Fails with [`RuntimeError::NodeGone`] when the node stopped
    /// receiving.
    pub async fn emit(&self, event: SessionEvent) -> Result<(), RuntimeError> {
        self.sender
            .send(event)
            .await
            .map_err(|_| RuntimeError::NodeGone)
    }

    /// Sends a step received now.
    pub async fn step(
        &self,
        source: Option<RawSpan>,
        parser_version: &str,
        payload: StepPayload,
    ) -> Result<(), RuntimeError> {
        self.emit(SessionEvent::Step(StepDraft {
            node_time: Timestamp::now(),
            source,
            parser_version: parser_version.to_owned(),
            turn_id: None,
            parent_call_id: None,
            payload,
        }))
        .await
    }

    /// Sends a notice.
    pub async fn notice(
        &self,
        level: NoticeLevel,
        code: &str,
        message: impl Into<String>,
    ) -> Result<(), RuntimeError> {
        self.emit(SessionEvent::Notice(Notice {
            level,
            code: code.to_owned(),
            message: message.into(),
        }))
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use qarig_protocol::domain::Verdict;

    #[test]
    fn verdicts_are_parsed_leniently() {
        assert_eq!(VerdictOutcome::parse(None), VerdictOutcome::Missing);
        assert_eq!(VerdictOutcome::parse(Some("  ")), VerdictOutcome::Missing);
        let ok = VerdictOutcome::parse(Some(r#"{"verdict":"failed","summary":"login broken"}"#));
        assert_eq!(ok.report().map(|r| r.verdict), Some(Verdict::Failed));
        assert!(matches!(
            VerdictOutcome::parse(Some("It passed!")),
            VerdictOutcome::Malformed { .. }
        ));
    }

    #[test]
    fn steps_are_cut_and_masked() {
        let redactor = Redactor::default();
        redactor.add("sk-secret");
        let draft = StepDraft {
            node_time: Timestamp::now(),
            source: Some(RawSpan {
                offset: 10,
                length: 20,
            }),
            parser_version: "test/1".into(),
            turn_id: None,
            parent_call_id: Some("toolu_1".into()),
            payload: StepPayload::Message {
                markdown: format!("key sk-secret {}", "x".repeat(MAX_STEP_TEXT_BYTES)),
            },
        };
        let step = draft.into_step(AttemptNo::FIRST, 1, &redactor);
        assert!(step.truncated);
        assert_eq!(step.parent_call_id.as_deref(), Some("toolu_1"));
        let StepPayload::Message { markdown } = &step.payload else {
            panic!("wrong payload");
        };
        assert!(markdown.starts_with("key ********* x"));
        assert_eq!(markdown.len(), MAX_STEP_TEXT_BYTES);
    }

    fn draft(payload: StepPayload) -> StepDraft {
        StepDraft {
            node_time: Timestamp::now(),
            source: None,
            parser_version: "test/1".into(),
            turn_id: None,
            parent_call_id: None,
            payload,
        }
    }

    #[test]
    fn every_field_is_masked_and_limited() {
        use qarig_protocol::steps::{PlanEntry, PlanEntryStatus, ToolKind, ToolStatus};
        let redactor = Redactor::default();
        let secret = r#"se"cr\et-7"#;
        redactor.add(secret);
        let call = draft(StepPayload::ToolCall {
            call_id: format!("id-{secret}"),
            tool_kind: ToolKind::Command,
            title: "curl".into(),
            input: serde_json::json!({ "header": format!("Bearer {secret}"), "port": 8080 }),
            status: ToolStatus::InProgress,
            mcp_server: Some(secret.to_owned()),
        })
        .into_step(AttemptNo::FIRST, 1, &redactor);
        let text = serde_json::to_string(&call).unwrap_or_default();
        assert!(!text.contains("cr"), "{text}");
        let StepPayload::ToolCall { input, .. } = &call.payload else {
            panic!("wrong payload");
        };
        // Structured masking keeps the input an object with its numbers.
        assert_eq!(input["port"], 8080);

        let plan = draft(StepPayload::Plan {
            entries: (0..MAX_PLAN_ENTRIES + 5)
                .map(|i| PlanEntry {
                    content: format!("{i} {secret} {}", "y".repeat(MAX_PLAN_ENTRY_BYTES)),
                    status: PlanEntryStatus::Pending,
                })
                .collect(),
        })
        .into_step(AttemptNo::FIRST, 2, &redactor);
        assert!(plan.truncated);
        let StepPayload::Plan { entries } = &plan.payload else {
            panic!("wrong payload");
        };
        assert_eq!(entries.len(), MAX_PLAN_ENTRIES);
        assert!(
            entries
                .iter()
                .all(|e| e.content.len() <= MAX_PLAN_ENTRY_BYTES)
        );
        assert!(!entries[0].content.contains("cr"));

        let change = draft(StepPayload::FileChange {
            path: "p".repeat(MAX_PATH_BYTES + 1),
            change: qarig_protocol::steps::FileChangeKind::Added,
            previous_path: None,
            additions: None,
            deletions: None,
        })
        .into_step(AttemptNo::FIRST, 3, &redactor);
        assert!(change.truncated);

        let (error, cut) = limit_event_text(
            &format!("{secret} {}", "z".repeat(MAX_EVENT_TEXT_BYTES)),
            &redactor,
        );
        assert!(cut && error.len() <= MAX_EVENT_TEXT_BYTES && !error.contains("cr"));
        let usage = limit_raw_usage(
            serde_json::json!({ "blob": "u".repeat(MAX_RAW_USAGE_BYTES) }),
            &redactor,
        );
        assert!(usage["truncatedBytes"].is_u64());
    }

    #[tokio::test]
    async fn sink_reports_a_gone_node() {
        let (sink, receiver) = EventSink::channel(1);
        drop(receiver);
        assert!(matches!(
            sink.notice(NoticeLevel::Info, "x", "y").await,
            Err(RuntimeError::NodeGone)
        ));
    }
}
