//! Steps: the normalised records an attempt is made of.
//!
//! Step kinds follow the session-update categories of the Agent Client Protocol (agent
//! message, thought, tool call, tool call update, plan) plus what qarig adds (file
//! changes, usage, errors, lifecycle). Runtimes parse the agent's raw output leniently
//! into steps; each step points back into the raw archive and records the parser version,
//! so `qarig reprocess` can rebuild steps when parsers improve.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use ts_rs::TS;

use crate::Timestamp;
use crate::ids::{AttemptNo, TurnId};
use crate::usage::TokenCounts;

/// The longest text a step carries inline, in bytes. Longer text is cut at a character
/// boundary and the step is marked `truncated`; the full text stays in the raw archive.
pub const MAX_STEP_TEXT_BYTES: usize = 64 * 1024;

/// A byte range in the attempt's raw archive (`protocol.ndjson`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
pub struct RawSpan {
    /// Byte offset of the first byte.
    pub offset: u64,
    /// Number of bytes.
    pub length: u64,
}

/// One record inside an attempt.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct Step {
    /// The attempt the step belongs to.
    pub attempt: AttemptNo,
    /// Position within the attempt, starting at 1, without gaps.
    pub seq: u64,
    /// When the node received the underlying output (node clock).
    pub node_time: Timestamp,
    /// Where the step came from in the raw archive; `None` for steps the node creates
    /// itself (for example lifecycle steps).
    pub source: Option<RawSpan>,
    /// The parser that produced the step, for example `codex-app-server/1`.
    pub parser_version: String,
    /// Whether text in the payload was cut ([`MAX_STEP_TEXT_BYTES`], or the plan and path
    /// limits in [`crate::node::limits`]).
    #[serde(default)]
    pub truncated: bool,
    /// The turn the step belongs to, if the runtime reports turn ids (for example Codex
    /// `turn_id`). The hub links the step to its `turns` row.
    #[serde(default)]
    pub turn_id: Option<TurnId>,
    /// The tool call that started the subagent this step belongs to, if it belongs to one
    /// (the `callId` of that `tool_call` step; protocol 1.1). `None` for the main agent's
    /// steps.
    #[serde(default)]
    pub parent_call_id: Option<String>,
    /// What happened.
    pub payload: StepPayload,
}

/// What a step records.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(
    tag = "kind",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
#[non_exhaustive]
pub enum StepPayload {
    /// The agent's reasoning, as far as the vendor exposes it (ACP `agent_thought_chunk`).
    Thinking {
        /// The text.
        text: String,
    },
    /// A message from the agent (ACP `agent_message_chunk`), in Markdown.
    Message {
        /// The Markdown text.
        markdown: String,
    },
    /// The agent invoked a tool (ACP `tool_call`).
    ToolCall {
        /// Identifies the call; `tool_result` steps refer to it.
        call_id: String,
        /// The kind of tool.
        tool_kind: ToolKind,
        /// A short human-readable title, for example the command line.
        title: String,
        /// The tool's input as reported by the runtime.
        input: serde_json::Value,
        /// The call's status when the step was recorded.
        status: ToolStatus,
        /// For MCP tools: the server name.
        mcp_server: Option<String>,
    },
    /// A tool call ended or produced output (ACP `tool_call_update`).
    ToolResult {
        /// The call this result belongs to.
        call_id: String,
        /// The call's status.
        status: ToolStatus,
        /// Output text (for commands: combined stdout and stderr).
        output: String,
        /// The exit code, for commands.
        exit_code: Option<i32>,
        /// How long the call took, in milliseconds.
        duration_ms: Option<u64>,
    },
    /// The agent changed a file. Paths are cut to [`crate::node::limits::MAX_PATH_BYTES`].
    FileChange {
        /// The file's path, relative to the working directory when possible.
        path: String,
        /// What happened to the file.
        change: FileChangeKind,
        /// The previous path, for renames.
        previous_path: Option<String>,
        /// Lines added, if known.
        additions: Option<u32>,
        /// Lines deleted, if known.
        deletions: Option<u32>,
    },
    /// The agent's plan (ACP `plan`); each plan step replaces the previous one. At most
    /// [`crate::node::limits::MAX_PLAN_ENTRIES`] entries of at most
    /// [`crate::node::limits::MAX_PLAN_ENTRY_BYTES`] each leave the node.
    Plan {
        /// The plan's entries in order.
        entries: Vec<PlanEntry>,
    },
    /// Token usage of a turn, for display. Billing-grade usage is recorded separately,
    /// one record per API request.
    Usage {
        /// The tokens.
        tokens: TokenCounts,
        /// The model, if known.
        model: Option<String>,
    },
    /// An error reported by the agent, its CLI or the parser.
    Error {
        /// The message.
        message: String,
        /// A machine-readable code, if any.
        code: Option<String>,
    },
    /// A lifecycle point of the session (see [`lifecycle`] for well-known values).
    Lifecycle {
        /// What happened.
        event: String,
        /// Details, if any.
        text: Option<String>,
    },
}

impl StepPayload {
    /// The payload's kind.
    pub fn kind(&self) -> StepKind {
        match self {
            Self::Thinking { .. } => StepKind::Thinking,
            Self::Message { .. } => StepKind::Message,
            Self::ToolCall { .. } => StepKind::ToolCall,
            Self::ToolResult { .. } => StepKind::ToolResult,
            Self::FileChange { .. } => StepKind::FileChange,
            Self::Plan { .. } => StepKind::Plan,
            Self::Usage { .. } => StepKind::Usage,
            Self::Error { .. } => StepKind::Error,
            Self::Lifecycle { .. } => StepKind::Lifecycle,
        }
    }
}

// The `kind` tag of `StepPayload`; each variant is the payload variant of the same name.
/// The kind of a step, for filtering.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum StepKind {
    /// The agent's reasoning.
    Thinking,
    /// A message of the agent.
    Message,
    /// A tool call (a command, an MCP tool, a web search).
    ToolCall,
    /// A tool call's result.
    ToolResult,
    /// A file the agent changed.
    FileChange,
    /// The agent's plan.
    Plan,
    /// Tokens used by a turn.
    Usage,
    /// An error.
    Error,
    /// A lifecycle event (turn started or ended, approvals, the process).
    Lifecycle,
}

impl StepKind {
    /// Every kind, in the order of [`StepPayload`].
    pub const ALL: [Self; 9] = [
        Self::Thinking,
        Self::Message,
        Self::ToolCall,
        Self::ToolResult,
        Self::FileChange,
        Self::Plan,
        Self::Usage,
        Self::Error,
        Self::Lifecycle,
    ];

    /// The wire name, for example `tool_call`.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Thinking => "thinking",
            Self::Message => "message",
            Self::ToolCall => "tool_call",
            Self::ToolResult => "tool_result",
            Self::FileChange => "file_change",
            Self::Plan => "plan",
            Self::Usage => "usage",
            Self::Error => "error",
            Self::Lifecycle => "lifecycle",
        }
    }

    /// Parses a wire name.
    pub fn parse(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|kind| kind.as_str() == name)
    }
}

/// Well-known values of [`StepPayload::Lifecycle`] `event`. Runtimes may add others.
pub mod lifecycle {
    /// The agent session started.
    pub const SESSION_STARTED: &str = "session_started";
    /// A turn started.
    pub const TURN_STARTED: &str = "turn_started";
    /// A turn ended.
    pub const TURN_COMPLETED: &str = "turn_completed";
    /// An interrupt was sent to the agent.
    pub const INTERRUPT_SENT: &str = "interrupt_sent";
    /// An approval request was answered from the definition.
    pub const APPROVAL_GRANTED: &str = "approval_granted";
    /// An approval request beyond the definition was denied.
    pub const APPROVAL_DENIED: &str = "approval_denied";
    /// The process tree was ended after the grace period.
    pub const PROCESS_TREE_KILLED: &str = "process_tree_killed";
    /// The agent process exited.
    pub const PROCESS_EXITED: &str = "process_exited";
    /// The agent asked something (`text`).
    pub const QUESTION_ASKED: &str = "question_asked";
    /// The agent got a message, or the answer to its question (`text`).
    pub const MESSAGE_RECEIVED: &str = "message_received";
}

/// The kind of tool a tool call used.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum ToolKind {
    /// A shell command.
    Command,
    /// A file edit (patch, write, delete).
    FileEdit,
    /// An MCP tool.
    Mcp,
    /// Web search or fetch.
    Web,
    /// Anything else.
    Other,
}

/// The status of a tool call (ACP `ToolCallStatus`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "snake_case")]
pub enum ToolStatus {
    /// Not started yet (for example waiting for approval).
    Pending,
    /// Running.
    InProgress,
    /// Finished successfully.
    Completed,
    /// Failed or was denied.
    Failed,
}

/// What happened to a file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "snake_case")]
pub enum FileChangeKind {
    /// Created.
    Added,
    /// Modified.
    Modified,
    /// Deleted.
    Deleted,
    /// Moved or renamed.
    Renamed,
}

/// One entry of an agent's plan.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
pub struct PlanEntry {
    /// What the entry is about.
    pub content: String,
    /// Its status.
    pub status: PlanEntryStatus,
}

/// The status of a plan entry (ACP `PlanEntryStatus`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "snake_case")]
pub enum PlanEntryStatus {
    /// Not started.
    Pending,
    /// Being worked on.
    InProgress,
    /// Done.
    Completed,
}

/// Cuts `text` to at most `max_bytes` bytes at a character boundary. Returns the text and
/// whether it was cut.
pub fn truncate_text(text: &str, max_bytes: usize) -> (&str, bool) {
    if text.len() <= max_bytes {
        return (text, false);
    }
    let mut end = max_bytes;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    (&text[..end], true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn step_kinds_match_payload_tags() {
        let payload = StepPayload::Error {
            message: "x".into(),
            code: None,
        };
        let value = serde_json::to_value(&payload).unwrap_or_default();
        assert_eq!(value["kind"], payload.kind().as_str());
        for kind in StepKind::ALL {
            assert_eq!(StepKind::parse(kind.as_str()), Some(kind));
            assert_eq!(
                serde_json::to_value(kind).unwrap_or_default(),
                kind.as_str()
            );
        }
    }

    #[test]
    fn truncates_at_char_boundary() {
        assert_eq!(truncate_text("abc", 5), ("abc", false));
        assert_eq!(truncate_text("aé", 2), ("a", true));
    }
}
