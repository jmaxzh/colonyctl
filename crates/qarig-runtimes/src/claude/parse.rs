//! Lenient parsing of Claude Code's `--output-format stream-json` lines into steps and
//! session events (parser `claude-stream-json/1`).
//!
//! Message and field names follow the Agent SDK's TypeScript declarations
//! (`@anthropic-ai/claude-agent-sdk` [`super::SDK_TYPES_VERSION`]: `SDKSystemMessage`,
//! `SDKAssistantMessage`, `SDKUserMessage`, `SDKResultMessage`, `SDKRateLimitEvent`,
//! `SDKPermissionDeniedMessage` and the other `system` subtypes), content blocks those of
//! the Anthropic Messages API, tool inputs the SDK's `sdk-tools.d.ts`. Only the fields
//! qarig uses are read; every line stays in the raw archive. A line that is not JSON
//! becomes an `error` step with code `unparsable_line`, a message of an unknown type a
//! `lifecycle` step `unhandled_message`; nothing here fails a session. The functions are
//! pure (no I/O), so archives can be parsed again later.
//!
//! | Message | Becomes |
//! |---|---|
//! | `system/init` | a `session_started` step; checked by the session ([`check_init`]) and reported ([`InitReport::details`]) |
//! | `assistant` | `text` → message (an error text when the message carries `error`), `thinking` → thinking, `tool_use` → tool call (Bash: a command; Edit, Write, NotebookEdit: a file edit, plus a file change once its result succeeds; TodoWrite: plus a plan; `mcp__<server>__<tool>`: an MCP tool) |
//! | `user` | `tool_result` blocks → tool results |
//! | `parent_tool_use_id` set | the step's `parentCallId` (a subagent's step) |
//! | `system` `compact_boundary`, `status`, `task_*`, `informational`, `notification` | lifecycle steps; `api_retry` an error step |
//! | `system/permission_denied`, `result.permission_denials` | `approval_denied` steps (each tool use once) |
//! | `rate_limit_event` | a rate limit snapshot with its `status`; `rejected` also an error step |
//! | `result` | the turn's end, decided by `is_error`; usage totals from `modelUsage` summed over models; the verdict from `structured_output` |

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use qarig_protocol::Timestamp;
use qarig_protocol::domain::{RuntimeId, VerdictReport};
use qarig_protocol::ids::SessionId;
use qarig_protocol::node::ActiveMcpServer;
use qarig_protocol::steps::{
    FileChangeKind, PlanEntry, PlanEntryStatus, StepPayload, ToolKind, ToolStatus, lifecycle,
    truncate_text,
};
use qarig_protocol::usage::{CumulativeUsage, RateLimitSnapshot, RateLimitStatus, TokenCounts};
use serde_json::{Map, Value, json};

use crate::info::BillingMode;
use crate::io::{SessionDetails, SessionEvent, TurnEnd, TurnStatus, VerdictOutcome};

/// The parser version recorded on every step.
pub(crate) const PARSER_VERSION: &str = "claude-stream-json/1";

/// The lifecycle event of a message type the parser does not know.
pub(crate) const UNHANDLED_MESSAGE: &str = "unhandled_message";

/// Known messages that only stay in the raw archive: progress and bookkeeping that would
/// flood the step log.
const ARCHIVED_ONLY: &[&str] = &[
    "tool_progress",
    "keep_alive",
    "stream_event",
    "auth_status",
    "prompt_suggestion",
    "tool_use_summary",
    "conversation_reset",
    "active_goal",
];

/// Known `system` subtypes that only stay in the raw archive.
const SYSTEM_ARCHIVED_ONLY: &[&str] = &[
    "hook_started",
    "hook_progress",
    "thinking_tokens",
    "session_state_changed",
    "control_request_progress",
    "background_tasks_changed",
    "commands_changed",
    "files_persisted",
    "memory_recall",
    "elicitation_complete",
    "local_command_output",
    "plugin_install",
];

/// What one line turned into.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Parsed {
    /// A step; `parent_call_id` is the subagent's tool call when the message came from a
    /// subagent (`parent_tool_use_id`).
    Step {
        /// The tool call of the subagent that produced it.
        parent_call_id: Option<String>,
        /// What happened.
        payload: StepPayload,
    },
    /// Any other session event.
    Event(SessionEvent),
    /// `system/init`, for the session's isolation check.
    Init(InitReport),
}

/// What `system/init` reported that the session checks, shows or reports
/// ([`InitReport::details`]).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct InitReport {
    /// `claude_code_version`.
    pub version: Option<String>,
    /// `model`.
    pub model: Option<String>,
    /// `permissionMode`.
    pub permission_mode: Option<String>,
    /// `mcp_servers`: name and status.
    pub mcp_servers: Vec<(String, String)>,
    /// `session_id`.
    pub session_id: Option<String>,
    /// `apiKeySource` (its values are kept as reported).
    pub api_key_source: Option<String>,
    /// `tools`: the tools the session offers.
    pub tools: Vec<String>,
    /// `plugins`: the names of the loaded plugins (their paths stay on the node).
    pub plugins: Vec<String>,
    /// `skills`: the names of the loaded skills.
    pub skills: Vec<String>,
    /// `agents`: the names of the subagents the session can start.
    pub agents: Vec<String>,
    /// `output_style`.
    pub output_style: Option<String>,
}

/// The most entries of each list a session report holds.
const MAX_REPORTED_NAMES: usize = 256;
/// The longest name a session report holds, in bytes.
const MAX_REPORTED_NAME_BYTES: usize = 256;

impl InitReport {
    /// What the session reports about itself from `system/init`
    /// ([`SessionEvent::SessionInfo`]): the CLI version, the model, the billing mode the
    /// runtime detected, the MCP servers that are not switched off, and the report for the
    /// environment fingerprint: the tools, MCP servers with their status, plugins, skills,
    /// subagents, model, permission mode, output style and API key source, as names only
    /// (sorted, at most [`MAX_REPORTED_NAMES`] of each, each cut to
    /// [`MAX_REPORTED_NAME_BYTES`]). The account comes with the telemetry instead.
    pub(crate) fn details(&self, billing: Option<BillingMode>) -> SessionDetails {
        let cut = |text: &str| truncate_text(text, MAX_REPORTED_NAME_BYTES).0.to_owned();
        let names = |list: &[String]| {
            let mut names: Vec<String> = list.iter().map(|name| cut(name)).collect();
            names.sort();
            names.dedup();
            names.truncate(MAX_REPORTED_NAMES);
            Value::from(names)
        };
        let mut servers: Vec<(String, String)> = self
            .mcp_servers
            .iter()
            .map(|(name, status)| (cut(name), cut(status)))
            .collect();
        servers.sort();
        servers.truncate(MAX_REPORTED_NAMES);
        let mut report = Map::new();
        report.insert("tools".to_owned(), names(&self.tools));
        report.insert(
            "mcpServers".to_owned(),
            Value::Array(
                servers
                    .iter()
                    .map(|(name, status)| json!({ "name": name, "status": status }))
                    .collect(),
            ),
        );
        report.insert("plugins".to_owned(), names(&self.plugins));
        report.insert("skills".to_owned(), names(&self.skills));
        report.insert("agents".to_owned(), names(&self.agents));
        for (key, value) in [
            ("model", &self.model),
            ("permissionMode", &self.permission_mode),
            ("outputStyle", &self.output_style),
            ("apiKeySource", &self.api_key_source),
        ] {
            if let Some(value) = value {
                report.insert(key.to_owned(), Value::String(cut(value)));
            }
        }
        SessionDetails {
            cli_version: self.version.clone(),
            model: self.model.clone(),
            billing,
            active_mcp: Some(
                servers
                    .into_iter()
                    .filter(|(_, status)| status != "disabled")
                    .map(|(name, status)| ActiveMcpServer { name, status })
                    .collect(),
            ),
            report: Some(report),
            ..SessionDetails::default()
        }
    }
}

/// The strings of a list field of `system/init`: string entries, or the `name` of object
/// entries (`plugins` are `{name, path}`).
fn name_list(message: &Value, key: &str) -> Vec<String> {
    message
        .get(key)
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| match item {
                    Value::String(name) => Some(name.clone()),
                    other => other.get("name")?.as_str().map(str::to_owned),
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Why `system/init` shows that the job does not run as asked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum InitProblem {
    /// Another permission mode (managed settings can force one).
    PermissionMode {
        /// The mode asked for.
        expected: String,
        /// The mode reported, if any.
        reported: Option<String>,
    },
    /// Active MCP servers that are not the job's.
    ExtraMcpServers(Vec<String>),
}

impl InitProblem {
    /// A message for people.
    pub(crate) fn message(&self) -> String {
        match self {
            Self::PermissionMode { expected, reported } => format!(
                "Claude Code runs in permission mode `{}` instead of `{expected}` (managed \
                 settings may force a mode); the job was stopped before it could act outside \
                 its permissions",
                reported.as_deref().unwrap_or("(none reported)")
            ),
            Self::ExtraMcpServers(names) => format!(
                "Claude Code loaded MCP servers that are not part of the job: {}; the job was \
                 stopped",
                names.join(", ")
            ),
        }
    }

    /// The error `send` returns once the problem is known.
    pub(crate) fn error(&self) -> crate::RuntimeError {
        match self {
            Self::PermissionMode { expected, reported } => crate::RuntimeError::PermissionMode {
                expected: expected.clone(),
                reported: reported.clone().unwrap_or_default(),
            },
            Self::ExtraMcpServers(names) => crate::RuntimeError::IsolationFailed {
                active: names.clone(),
            },
        }
    }
}

/// Checks `system/init` against the plan: the permission mode must be the one asked for,
/// and every MCP server it lists that is not switched off (`disabled`) must be the job's.
pub(crate) fn check_init(
    init: &InitReport,
    permission_mode: &str,
    servers: &[String],
) -> Result<(), InitProblem> {
    if init.permission_mode.as_deref() != Some(permission_mode) {
        return Err(InitProblem::PermissionMode {
            expected: permission_mode.to_owned(),
            reported: init.permission_mode.clone(),
        });
    }
    let mut extra: Vec<String> = init
        .mcp_servers
        .iter()
        .filter(|(name, status)| status != "disabled" && !servers.contains(name))
        .map(|(name, _)| name.clone())
        .collect();
    extra.sort();
    extra.dedup();
    if extra.is_empty() {
        Ok(())
    } else {
        Err(InitProblem::ExtraMcpServers(extra))
    }
}

/// A file edit whose change is recorded once its tool result succeeds.
#[derive(Debug, Clone, PartialEq)]
struct PendingEdit {
    path: String,
    change: FileChangeKind,
    additions: Option<u32>,
    deletions: Option<u32>,
}

/// Turns stream-json lines into steps and events. Keeps what spans lines: the file edits
/// waiting for their results, the tool uses already recorded as denied, and whether the
/// current turn was interrupted or hit a rejected rate limit.
#[derive(Debug, Clone)]
pub(crate) struct Parser {
    session_id: SessionId,
    cwd: PathBuf,
    model: Option<String>,
    verdict: bool,
    interrupted: bool,
    rejected: bool,
    denied: HashSet<String>,
    edits: HashMap<String, PendingEdit>,
    /// What the session this one is a copy of had used.
    copied: TokenCounts,
}

impl Parser {
    /// A parser for a session in `cwd`; `model` is the model asked for, `verdict` whether
    /// a structured verdict was.
    pub(crate) fn new(
        session_id: SessionId,
        cwd: PathBuf,
        model: Option<String>,
        verdict: bool,
    ) -> Self {
        Self {
            session_id,
            cwd,
            model,
            verdict,
            interrupted: false,
            rejected: false,
            denied: HashSet::new(),
            edits: HashMap::new(),
            copied: TokenCounts::default(),
        }
    }

    /// For a copy of an earlier session, which had used `usage`.
    pub(crate) fn copied(mut self, usage: Option<TokenCounts>) -> Self {
        self.copied = usage.unwrap_or_default();
        self
    }

    /// The copy's own id is known.
    pub(crate) fn set_session(&mut self, id: SessionId) {
        self.session_id = id;
    }

    /// qarig sent the interrupt control request: an `error_during_execution` result of
    /// this turn is the interrupt's.
    pub(crate) fn interrupt_sent(&mut self) {
        self.interrupted = true;
    }

    /// Parses one line from Claude Code's stdout (a JSON value).
    pub(crate) fn line(&mut self, message: &Value) -> Vec<Parsed> {
        let Some(kind) = message.get("type").and_then(Value::as_str) else {
            return vec![step(None, parse_error("a message without `type`"))];
        };
        let subtype = message
            .get("subtype")
            .and_then(Value::as_str)
            .unwrap_or_default();
        match (kind, subtype) {
            ("system", "init") => self.init(message),
            ("assistant", _) => self.assistant(message),
            ("user", _) => self.user(message),
            ("result", _) => self.result(message),
            ("rate_limit_event", _) => self.rate_limit(message),
            ("system", _) => self.system(subtype, message),
            (kind, _) if ARCHIVED_ONLY.contains(&kind) => Vec::new(),
            (kind, subtype) => {
                let text = if subtype.is_empty() {
                    kind.to_owned()
                } else {
                    format!("{kind}/{subtype}")
                };
                vec![step(None, lifecycle_step(UNHANDLED_MESSAGE, Some(text)))]
            }
        }
    }

    fn init(&mut self, message: &Value) -> Vec<Parsed> {
        let text = |key: &str| message.get(key).and_then(Value::as_str).map(str::to_owned);
        let init = InitReport {
            version: text("claude_code_version"),
            model: text("model"),
            permission_mode: text("permissionMode"),
            mcp_servers: message
                .get("mcp_servers")
                .and_then(Value::as_array)
                .map(|servers| {
                    servers
                        .iter()
                        .filter_map(|server| {
                            let name = server.get("name")?.as_str()?.to_owned();
                            let status = server
                                .get("status")
                                .and_then(Value::as_str)
                                .unwrap_or("unknown")
                                .to_owned();
                            Some((name, status))
                        })
                        .collect()
                })
                .unwrap_or_default(),
            session_id: text("session_id"),
            api_key_source: text("apiKeySource"),
            tools: name_list(message, "tools"),
            plugins: name_list(message, "plugins"),
            skills: name_list(message, "skills"),
            agents: name_list(message, "agents"),
            output_style: text("output_style"),
        };
        if init.model.is_some() {
            self.model.clone_from(&init.model);
        }
        let servers: Vec<String> = init
            .mcp_servers
            .iter()
            .map(|(name, status)| format!("{name} ({status})"))
            .collect();
        let description = format!(
            "Claude Code {}, model {}, permission mode {}, MCP servers: {}",
            init.version.as_deref().unwrap_or("?"),
            init.model.as_deref().unwrap_or("?"),
            init.permission_mode.as_deref().unwrap_or("?"),
            if servers.is_empty() {
                "none".to_owned()
            } else {
                servers.join(", ")
            }
        );
        vec![
            step(
                None,
                lifecycle_step(lifecycle::SESSION_STARTED, Some(description)),
            ),
            Parsed::Init(init),
        ]
    }

    fn assistant(&mut self, message: &Value) -> Vec<Parsed> {
        let parent = parent_of(message);
        let Some(content) = message
            .get("message")
            .and_then(|m| m.get("content"))
            .and_then(Value::as_array)
        else {
            return vec![step(
                parent,
                parse_error("an assistant message without content"),
            )];
        };
        let error = message.get("error").and_then(Value::as_str);
        let mut out = Vec::new();
        let mut texts = 0;
        for block in content {
            match block.get("type").and_then(Value::as_str) {
                Some("text") => {
                    let text = block
                        .get("text")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    if text.trim().is_empty() {
                        continue;
                    }
                    texts += 1;
                    let payload = match error {
                        Some(code) => StepPayload::Error {
                            message: text.to_owned(),
                            code: Some(code.to_owned()),
                        },
                        None => StepPayload::Message {
                            markdown: text.to_owned(),
                        },
                    };
                    out.push(step(parent.clone(), payload));
                }
                Some("thinking") => {
                    let text = block
                        .get("thinking")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    if !text.trim().is_empty() {
                        out.push(step(
                            parent.clone(),
                            StepPayload::Thinking {
                                text: text.to_owned(),
                            },
                        ));
                    }
                }
                Some("tool_use") => out.extend(self.tool_use(block, parent.as_deref())),
                _ => {}
            }
        }
        if let Some(code) = error
            && texts == 0
        {
            out.push(step(
                parent,
                StepPayload::Error {
                    message: format!("the API request failed: {code}"),
                    code: Some(code.to_owned()),
                },
            ));
        }
        out
    }

    fn tool_use(&mut self, block: &Value, parent: Option<&str>) -> Vec<Parsed> {
        let parent = parent.map(str::to_owned);
        let (Some(id), Some(name)) = (
            block.get("id").and_then(Value::as_str),
            block.get("name").and_then(Value::as_str),
        ) else {
            return vec![step(
                parent,
                parse_error("a `tool_use` block without id or name"),
            )];
        };
        let input = block.get("input").cloned().unwrap_or(Value::Null);
        let field = |key: &str| input.get(key).and_then(Value::as_str);
        let (tool_kind, title, mcp_server) = match name {
            "Bash" | "PowerShell" => (
                ToolKind::Command,
                field("command").unwrap_or(name).to_owned(),
                None,
            ),
            "Edit" | "Write" | "NotebookEdit" => {
                let path = field("file_path")
                    .or_else(|| field("notebook_path"))
                    .map(|p| self.relative(p));
                (
                    ToolKind::FileEdit,
                    path.unwrap_or_else(|| name.to_owned()),
                    None,
                )
            }
            "WebFetch" => (ToolKind::Web, field("url").unwrap_or(name).to_owned(), None),
            "WebSearch" => (
                ToolKind::Web,
                field("query").unwrap_or(name).to_owned(),
                None,
            ),
            "Read" => (
                ToolKind::Other,
                field("file_path")
                    .map(|p| format!("Read {}", self.relative(p)))
                    .unwrap_or_else(|| name.to_owned()),
                None,
            ),
            "Glob" | "Grep" => (
                ToolKind::Other,
                field("pattern")
                    .map(|p| format!("{name} {p}"))
                    .unwrap_or_else(|| name.to_owned()),
                None,
            ),
            "Agent" => (
                ToolKind::Other,
                field("description")
                    .map(|d| format!("Agent: {d}"))
                    .unwrap_or_else(|| name.to_owned()),
                None,
            ),
            _ => match mcp_tool(name) {
                Some((server, tool)) => (ToolKind::Mcp, tool.to_owned(), Some(server.to_owned())),
                None => (ToolKind::Other, name.to_owned(), None),
            },
        };
        let mut out = vec![step(
            parent.clone(),
            StepPayload::ToolCall {
                call_id: id.to_owned(),
                tool_kind,
                title,
                input: input.clone(),
                status: ToolStatus::InProgress,
                mcp_server,
            },
        )];
        match name {
            "TodoWrite" => {
                let entries = input
                    .get("todos")
                    .and_then(Value::as_array)
                    .map(|todos| {
                        todos
                            .iter()
                            .filter_map(|todo| {
                                Some(PlanEntry {
                                    content: todo.get("content")?.as_str()?.to_owned(),
                                    status: match todo.get("status").and_then(Value::as_str) {
                                        Some("completed") => PlanEntryStatus::Completed,
                                        Some("in_progress") => PlanEntryStatus::InProgress,
                                        _ => PlanEntryStatus::Pending,
                                    },
                                })
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                out.push(step(parent, StepPayload::Plan { entries }));
            }
            "Edit" | "Write" | "NotebookEdit" => {
                if let Some(edit) = self.pending_edit(name, &input) {
                    self.edits.insert(id.to_owned(), edit);
                }
            }
            _ => {}
        }
        out
    }

    /// The change an edit makes, as far as its input tells: `Edit` replaces lines,
    /// `Write` writes a whole file (new or not: it is recorded as modified),
    /// `NotebookEdit` changes a cell.
    fn pending_edit(&self, name: &str, input: &Value) -> Option<PendingEdit> {
        let lines = |key: &str| {
            input
                .get(key)
                .and_then(Value::as_str)
                .map(|text| count(text.lines().count()))
        };
        let path = input
            .get("file_path")
            .or_else(|| input.get("notebook_path"))
            .and_then(Value::as_str)
            .map(|p| self.relative(p))?;
        let (additions, deletions) = match name {
            "Edit" => (lines("new_string"), lines("old_string")),
            "Write" => (lines("content"), None),
            _ => (None, None),
        };
        Some(PendingEdit {
            path,
            change: FileChangeKind::Modified,
            additions,
            deletions,
        })
    }

    fn user(&mut self, message: &Value) -> Vec<Parsed> {
        if message.get("isReplay").and_then(Value::as_bool) == Some(true) {
            return Vec::new();
        }
        let parent = parent_of(message);
        let Some(content) = message
            .get("message")
            .and_then(|m| m.get("content"))
            .and_then(Value::as_array)
        else {
            // A text message (for example a prompt echoed back): archived only.
            return Vec::new();
        };
        let mut out = Vec::new();
        for block in content {
            if block.get("type").and_then(Value::as_str) != Some("tool_result") {
                continue;
            }
            let Some(id) = block.get("tool_use_id").and_then(Value::as_str) else {
                out.push(step(
                    parent.clone(),
                    parse_error("a `tool_result` block without `tool_use_id`"),
                ));
                continue;
            };
            let failed = block.get("is_error").and_then(Value::as_bool) == Some(true);
            out.push(step(
                parent.clone(),
                StepPayload::ToolResult {
                    call_id: id.to_owned(),
                    status: if failed {
                        ToolStatus::Failed
                    } else {
                        ToolStatus::Completed
                    },
                    output: result_text(block.get("content")),
                    exit_code: None,
                    duration_ms: None,
                },
            ));
            if let Some(edit) = self.edits.remove(id)
                && !failed
            {
                out.push(step(
                    parent.clone(),
                    StepPayload::FileChange {
                        path: edit.path,
                        change: edit.change,
                        previous_path: None,
                        additions: edit.additions,
                        deletions: edit.deletions,
                    },
                ));
            }
        }
        out
    }

    fn system(&mut self, subtype: &str, message: &Value) -> Vec<Parsed> {
        let text = |key: &str| message.get(key).and_then(Value::as_str).map(str::to_owned);
        let payload = match subtype {
            "compact_boundary" => {
                let meta = message.get("compact_metadata");
                let trigger = meta
                    .and_then(|m| m.get("trigger"))
                    .and_then(Value::as_str)
                    .unwrap_or("?");
                let before = meta
                    .and_then(|m| m.get("pre_tokens"))
                    .and_then(Value::as_u64);
                lifecycle_step(
                    "compacted",
                    Some(match before {
                        Some(tokens) => format!("{trigger}, {tokens} tokens before"),
                        None => trigger.to_owned(),
                    }),
                )
            }
            "status" => match text("status") {
                Some(status) => lifecycle_step("status", Some(status)),
                None => return Vec::new(),
            },
            "api_retry" => {
                let number = |key: &str| message.get(key).and_then(Value::as_u64);
                let status = number("error_status")
                    .map(|s| format!("status {s}, "))
                    .unwrap_or_default();
                StepPayload::Error {
                    message: format!(
                        "an API request failed ({status}{}); retry {} of {} in {} ms",
                        text("error").as_deref().unwrap_or("unknown error"),
                        number("attempt").map_or("?".to_owned(), |n| n.to_string()),
                        number("max_retries").map_or("?".to_owned(), |n| n.to_string()),
                        number("retry_delay_ms").map_or("?".to_owned(), |n| n.to_string()),
                    ),
                    code: Some("api_retry".to_owned()),
                }
            }
            "task_started" | "task_progress" | "task_notification" | "task_updated" => {
                let detail = text("summary")
                    .or_else(|| text("description"))
                    .or_else(|| text("status"));
                lifecycle_step(subtype, detail)
            }
            "permission_denied" => {
                if let Some(id) = text("tool_use_id") {
                    self.denied.insert(id);
                }
                lifecycle_step(
                    lifecycle::APPROVAL_DENIED,
                    Some(format!(
                        "{}: {}",
                        text("tool_name").as_deref().unwrap_or("a tool"),
                        text("message").as_deref().unwrap_or("denied")
                    )),
                )
            }
            "informational" | "notification" => {
                lifecycle_step(subtype, text("content").or_else(|| text("text")))
            }
            "hook_response" => {
                if text("outcome").as_deref() != Some("error") {
                    return Vec::new();
                }
                StepPayload::Error {
                    message: format!(
                        "hook {} failed: {}",
                        text("hook_name").as_deref().unwrap_or("?"),
                        text("stderr").as_deref().unwrap_or_default()
                    ),
                    code: Some("hook_failed".to_owned()),
                }
            }
            subtype if SYSTEM_ARCHIVED_ONLY.contains(&subtype) => return Vec::new(),
            subtype => lifecycle_step(UNHANDLED_MESSAGE, Some(format!("system/{subtype}"))),
        };
        vec![step(parent_of(message), payload)]
    }

    fn rate_limit(&mut self, message: &Value) -> Vec<Parsed> {
        let Some(info) = message.get("rate_limit_info") else {
            return vec![step(
                None,
                parse_error("a `rate_limit_event` without `rate_limit_info`"),
            )];
        };
        let status = match info.get("status").and_then(Value::as_str) {
            Some("allowed") => Some(RateLimitStatus::Allowed),
            Some("allowed_warning") => Some(RateLimitStatus::AllowedWarning),
            Some("rejected") => Some(RateLimitStatus::Rejected),
            Some(_) => Some(RateLimitStatus::Unknown),
            None => None,
        };
        let kind = info.get("rateLimitType").and_then(Value::as_str);
        let resets_at = info
            .get("resetsAt")
            .and_then(Value::as_f64)
            .and_then(epoch_timestamp);
        let snapshot = RateLimitSnapshot {
            runtime: RuntimeId::ClaudeCode,
            limit_id: kind.unwrap_or("claude").to_owned(),
            plan: None,
            window_minutes: match kind {
                Some("five_hour") => Some(300),
                Some(kind) if kind.starts_with("seven_day") => Some(7 * 24 * 60),
                _ => None,
            },
            used: None,
            limit: None,
            // `utilization`'s unit is not documented: kept in the raw archive only.
            used_percent: None,
            resets_at,
            observed_at: Timestamp::now(),
            status,
            credits: None,
            spend_limit_reached: None,
            main: None,
        };
        let mut out = Vec::new();
        if status == Some(RateLimitStatus::Rejected) {
            self.rejected = true;
            let resets = resets_at
                .map(|at| format!("; it resets at {at}"))
                .unwrap_or_default();
            out.push(step(
                None,
                StepPayload::Error {
                    message: format!(
                        "the account's {} usage limit is reached{resets}",
                        kind.unwrap_or("Claude")
                    ),
                    code: Some("rate_limited".to_owned()),
                },
            ));
        }
        out.push(Parsed::Event(SessionEvent::RateLimit(snapshot)));
        out
    }

    fn result(&mut self, message: &Value) -> Vec<Parsed> {
        let subtype = message
            .get("subtype")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        // `is_error` decides; `subtype` can be `success` while it is true (headless page).
        let is_error = message
            .get("is_error")
            .and_then(Value::as_bool)
            .unwrap_or(subtype != "success");
        let mut out = Vec::new();
        for denial in message
            .get("permission_denials")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let id = denial
                .get("tool_use_id")
                .and_then(Value::as_str)
                .unwrap_or_default();
            if !id.is_empty() && !self.denied.insert(id.to_owned()) {
                continue;
            }
            let tool = denial
                .get("tool_name")
                .and_then(Value::as_str)
                .unwrap_or("a tool");
            out.push(step(
                None,
                lifecycle_step(lifecycle::APPROVAL_DENIED, Some(format!("{tool}: denied"))),
            ));
        }
        if let Some(models) = message.get("modelUsage").and_then(Value::as_object) {
            let tokens = model_usage_totals(models);
            let tokens = if covers_whole_session(models, message) {
                tokens.since(&self.copied).unwrap_or(tokens)
            } else {
                tokens
            };
            let model = match models.len() {
                1 => models.keys().next().cloned(),
                _ => self.model.clone(),
            };
            if tokens.total() > 0 {
                out.push(step(None, StepPayload::Usage { tokens, model }));
            }
            out.push(Parsed::Event(SessionEvent::UsageTotals(CumulativeUsage {
                session_id: Some(self.session_id.clone()),
                tokens,
                raw_usage_json: json!({
                    "usage": message.get("usage").cloned().unwrap_or(Value::Null),
                    "modelUsage": Value::Object(models.clone()),
                    "total_cost_usd": message.get("total_cost_usd").cloned().unwrap_or(Value::Null),
                }),
            })));
        }
        if self.verdict {
            let verdict = match message.get("structured_output") {
                None | Some(Value::Null) => VerdictOutcome::Missing,
                Some(output) => match serde_json::from_value::<VerdictReport>(output.clone()) {
                    Ok(report) => VerdictOutcome::Reported(report),
                    Err(e) => VerdictOutcome::Malformed {
                        detail: e.to_string(),
                    },
                },
            };
            out.push(Parsed::Event(SessionEvent::Verdict(verdict)));
        }
        let status = if !is_error {
            TurnStatus::Completed
        } else if self.interrupted && subtype == "error_during_execution" {
            TurnStatus::Interrupted
        } else if self.rejected {
            TurnStatus::QuotaExhausted
        } else {
            TurnStatus::Failed
        };
        let error = is_error.then(|| {
            let errors: Vec<&str> = message
                .get("errors")
                .and_then(Value::as_array)
                .map(|errors| errors.iter().filter_map(Value::as_str).collect())
                .unwrap_or_default();
            if !errors.is_empty() {
                errors.join("; ")
            } else if let Some(text) = message
                .get("result")
                .and_then(Value::as_str)
                .filter(|t| !t.trim().is_empty())
            {
                text.to_owned()
            } else {
                format!("Claude Code ended the turn with `{subtype}`")
            }
        });
        let mut text = subtype.clone();
        if is_error && subtype == "success" {
            text.push_str(", is_error");
        }
        out.push(step(
            None,
            lifecycle_step(lifecycle::TURN_COMPLETED, Some(text)),
        ));
        out.push(Parsed::Event(SessionEvent::TurnEnded(TurnEnd {
            turn_id: None,
            status,
            error,
        })));
        self.interrupted = false;
        self.rejected = false;
        out
    }

    /// A path relative to the working directory when it lies inside it.
    fn relative(&self, path: &str) -> String {
        Path::new(path)
            .strip_prefix(&self.cwd)
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|_| path.to_owned())
    }
}

/// Whether a result's `modelUsage` includes the session this one is a copy of. The
/// documentation says it of `total_cost_usd` only, so the two are compared: they cover the same
/// when the models' costs add up to the total.
fn covers_whole_session(models: &serde_json::Map<String, Value>, message: &Value) -> bool {
    let total = message.get("total_cost_usd").and_then(Value::as_f64);
    let models: f64 = models
        .values()
        .filter_map(|usage| usage.get("costUSD").and_then(Value::as_f64))
        .sum();
    total.is_some_and(|total| total > 0.0 && models >= total * 0.999)
}

/// The usage totals of a result's `modelUsage`, summed over models: `inputTokens` are the
/// uncached input (the API's input tokens exclude the cache), `cacheReadInputTokens` the
/// cache reads, `cacheCreationInputTokens` the cache writes, `outputTokens` the output;
/// `thinkingTokens`, when reported, the reasoning part of the output.
pub(crate) fn model_usage_totals(models: &serde_json::Map<String, Value>) -> TokenCounts {
    let mut total = TokenCounts::default();
    for usage in models.values() {
        let n = |key: &str| usage.get(key).and_then(Value::as_u64);
        total = total
            + TokenCounts {
                input_uncached: n("inputTokens").unwrap_or(0),
                cache_read: n("cacheReadInputTokens").unwrap_or(0),
                cache_write: n("cacheCreationInputTokens").unwrap_or(0),
                output: n("outputTokens").unwrap_or(0),
                reasoning: n("thinkingTokens"),
            };
    }
    total
}

/// `mcp__<server>__<tool>` split into server and tool.
pub(crate) fn mcp_tool(name: &str) -> Option<(&str, &str)> {
    name.strip_prefix("mcp__")?
        .split_once("__")
        .filter(|(server, tool)| !server.is_empty() && !tool.is_empty())
}

/// A tool result's text: the string, or the text blocks joined by newlines (other blocks,
/// such as images, as a note).
fn result_text(content: Option<&Value>) -> String {
    match content {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Array(blocks)) => blocks
            .iter()
            .map(|block| match block.get("text").and_then(Value::as_str) {
                Some(text) => text.to_owned(),
                None => format!(
                    "[{}]",
                    block
                        .get("type")
                        .and_then(Value::as_str)
                        .unwrap_or("content")
                ),
            })
            .collect::<Vec<_>>()
            .join("\n"),
        Some(Value::Null) | None => String::new(),
        Some(other) => other.to_string(),
    }
}

/// A time given as seconds or milliseconds since the epoch (`resetsAt`'s unit is not
/// documented): values below 10^11 are seconds, which covers dates until the year 5138.
fn epoch_timestamp(value: f64) -> Option<Timestamp> {
    if !value.is_finite() || value <= 0.0 {
        return None;
    }
    let millis = if value < 1e11 { value * 1000.0 } else { value };
    // Saturating float-to-int conversion; a value out of range is refused below.
    #[allow(clippy::cast_possible_truncation)]
    let millis = millis as i64;
    Timestamp::from_unix_millis(millis).ok()
}

fn parent_of(message: &Value) -> Option<String> {
    message
        .get("parent_tool_use_id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .map(str::to_owned)
}

fn count(n: usize) -> u32 {
    u32::try_from(n).unwrap_or(u32::MAX)
}

fn step(parent_call_id: Option<String>, payload: StepPayload) -> Parsed {
    Parsed::Step {
        parent_call_id,
        payload,
    }
}

fn lifecycle_step(event: &str, text: Option<String>) -> StepPayload {
    StepPayload::Lifecycle {
        event: event.to_owned(),
        text,
    }
}

fn parse_error(what: &str) -> StepPayload {
    StepPayload::Error {
        message: format!("cannot parse a line from Claude Code: {what}"),
        code: Some("parse_error".to_owned()),
    }
}

/// The step for a line that is not a JSON object.
pub(crate) fn unparsable_line(error: &str) -> StepPayload {
    StepPayload::Error {
        message: format!("cannot parse a line from Claude Code: {error}"),
        code: Some("unparsable_line".to_owned()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Replays a hand-written fixture (`tests/fixtures/claude/`) through the parser, the
    /// way the session feeds it, and describes the steps, events and the end-of-turn
    /// decision for a snapshot.
    fn replay(fixture: &str) -> String {
        let verdict = fixture.lines().any(|l| l.trim() == "#> verdict");
        let mut parser = Parser::new(
            SessionId::new("3b2f6c1e-8d4a-5f7b-9c0e-1a2b3c4d5e6f"),
            PathBuf::from("/home/me/project"),
            Some("claude-fable-5-2".into()),
            verdict,
        );
        let mut out = String::new();
        let mut decision: Option<TurnStatus> = None;
        for line in fixture.lines() {
            if let Some(directive) = line.strip_prefix("#>") {
                let directive = directive.trim();
                if directive == "interrupt" {
                    parser.interrupt_sent();
                    out.push_str("> qarig sends the interrupt control request\n");
                } else if let Some(text) = directive.strip_prefix("stderr ") {
                    out.push_str(&format!(
                        "> stderr (archived, shown when the process exits): {text}\n"
                    ));
                }
                continue;
            }
            if line.starts_with('#') || line.trim().is_empty() {
                continue;
            }
            let parsed = match serde_json::from_str::<Value>(line) {
                Ok(message @ Value::Object(_)) => parser.line(&message),
                Ok(_) => vec![step(None, unparsable_line("not a JSON object"))],
                Err(e) => vec![step(None, unparsable_line(&e.to_string()))],
            };
            for parsed in parsed {
                out.push_str(&describe(&parsed));
                out.push('\n');
                if let Parsed::Event(SessionEvent::TurnEnded(end)) = &parsed {
                    decision = Some(end.status);
                }
            }
        }
        out.push_str(match decision {
            Some(TurnStatus::Completed) => "decision: completed",
            Some(TurnStatus::Interrupted) => "decision: stopped (after qarig's interrupt)",
            Some(TurnStatus::QuotaExhausted) => "decision: quota_exhausted",
            Some(TurnStatus::IsolationFailed) => "decision: infra_error",
            Some(_) => "decision: agent_error",
            None => "decision: agent_error (no result; decided when the process exits)",
        });
        out.push('\n');
        out
    }

    fn describe(parsed: &Parsed) -> String {
        match parsed {
            Parsed::Step {
                parent_call_id,
                payload,
            } => {
                let json = serde_json::to_string(payload).unwrap_or_default();
                match parent_call_id {
                    Some(parent) => format!("step (subagent of {parent}): {json}"),
                    None => format!("step: {json}"),
                }
            }
            Parsed::Init(init) => format!(
                "init: version {:?}, model {:?}, permission mode {:?}, MCP servers {:?}, apiKeySource {:?}",
                init.version,
                init.model,
                init.permission_mode,
                init.mcp_servers,
                init.api_key_source
            ),
            Parsed::Event(SessionEvent::UsageTotals(totals)) => {
                let raw: Vec<&String> = totals
                    .raw_usage_json
                    .as_object()
                    .map(|o| o.keys().collect())
                    .unwrap_or_default();
                format!(
                    "usage totals: {}; raw {raw:?}",
                    serde_json::to_string(&totals.tokens).unwrap_or_default()
                )
            }
            Parsed::Event(SessionEvent::RateLimit(snapshot)) => format!(
                "rate limit: {} window {:?} status {:?} resets at {} used {:?}",
                snapshot.limit_id,
                snapshot.window_minutes,
                snapshot.status,
                snapshot
                    .resets_at
                    .map_or_else(|| "?".to_owned(), |t| t.to_string()),
                snapshot.used_percent
            ),
            Parsed::Event(SessionEvent::Verdict(verdict)) => format!("verdict: {verdict:?}"),
            Parsed::Event(SessionEvent::TurnEnded(end)) => {
                format!("turn ended: {:?}, error {:?}", end.status, end.error)
            }
            Parsed::Event(other) => format!("event: {other:?}"),
        }
    }

    macro_rules! fixture {
        ($name:literal) => {
            insta::assert_snapshot!(
                $name,
                replay(include_str!(concat!(
                    "../../tests/fixtures/claude/",
                    $name,
                    ".jsonl"
                )))
            );
        };
    }

    #[test]
    fn fixtures_replay_into_steps_usage_and_decisions() {
        fixture!("text");
        fixture!("thinking");
        fixture!("tools");
        fixture!("structured");
        fixture!("no-verdict");
        fixture!("is-error");
        fixture!("max-turns");
        fixture!("verdict-retries");
        fixture!("interrupted");
        fixture!("rate-limited");
        fixture!("retry-compact");
        fixture!("denied");
        fixture!("unknown");
        fixture!("crash");
    }

    fn parser(verdict: bool) -> Parser {
        Parser::new(
            SessionId::new("8d0c"),
            PathBuf::from("/home/me/project"),
            Some("claude-fable-5-2".into()),
            verdict,
        )
    }

    #[test]
    fn init_is_checked_against_the_plan() {
        let init = InitReport {
            permission_mode: Some("acceptEdits".into()),
            mcp_servers: vec![
                ("mobile".into(), "connected".into()),
                ("old".into(), "disabled".into()),
            ],
            ..InitReport::default()
        };
        assert_eq!(check_init(&init, "acceptEdits", &["mobile".into()]), Ok(()));
        let extra = check_init(&init, "acceptEdits", &[]);
        assert_eq!(
            extra,
            Err(InitProblem::ExtraMcpServers(vec!["mobile".into()]))
        );
        let mode = check_init(&init, "dontAsk", &["mobile".into()]);
        assert!(matches!(mode, Err(InitProblem::PermissionMode { .. })));
        let message = mode.err().map(|p| p.message()).unwrap_or_default();
        assert!(
            message.contains("`acceptEdits` instead of `dontAsk`"),
            "{message}"
        );
        let missing = InitReport::default();
        assert!(check_init(&missing, "dontAsk", &[]).is_err());
    }

    /// `system/init` becomes the session's report: names only (plugin paths stay on the
    /// node), sorted, with the servers that are not switched off as the active ones.
    #[test]
    fn init_becomes_the_session_report() {
        let mut p = parser(false);
        let init = json!({
            "type": "system", "subtype": "init", "session_id": "8d0c",
            "claude_code_version": "2.1.357", "model": "claude-fable-5-2",
            "permissionMode": "acceptEdits", "apiKeySource": "none", "output_style": "default",
            "cwd": "/home/me/project",
            "tools": ["Read", "Edit", "Bash", "mcp__mobile__tap"],
            "mcp_servers": [{"name": "mobile", "status": "connected"}, {"name": "old", "status": "disabled"}],
            "plugins": [{"name": "qarig-job", "path": "/home/me/data/jobs/12-1-57/plugin"}],
            "skills": ["qarig-job:api-kit"],
            "agents": ["general-purpose", "Explore"],
            "slash_commands": ["compact"]
        });
        let report = p
            .line(&init)
            .into_iter()
            .find_map(|parsed| match parsed {
                Parsed::Init(init) => Some(init),
                _ => None,
            })
            .unwrap_or_else(|| panic!("no init"));
        let details = report.details(Some(BillingMode::Subscription));
        assert_eq!(details.cli_version.as_deref(), Some("2.1.357"));
        assert_eq!(details.model.as_deref(), Some("claude-fable-5-2"));
        assert_eq!(details.billing, Some(BillingMode::Subscription));
        assert_eq!(details.account_id, None);
        assert_eq!(
            details.active_mcp,
            Some(vec![ActiveMcpServer {
                name: "mobile".into(),
                status: "connected".into()
            }])
        );
        assert_eq!(
            details.report.map(Value::Object),
            Some(json!({
                "tools": ["Bash", "Edit", "Read", "mcp__mobile__tap"],
                "mcpServers": [{"name": "mobile", "status": "connected"}, {"name": "old", "status": "disabled"}],
                "plugins": ["qarig-job"],
                "skills": ["qarig-job:api-kit"],
                "agents": ["Explore", "general-purpose"],
                "model": "claude-fable-5-2",
                "permissionMode": "acceptEdits",
                "outputStyle": "default",
                "apiKeySource": "none"
            }))
        );
        // A sparse init still reports what it has.
        let sparse = InitReport::default().details(None);
        assert_eq!(sparse.active_mcp, Some(vec![]));
        let mut keys: Vec<String> = sparse
            .report
            .map(|r| r.keys().cloned().collect())
            .unwrap_or_default();
        keys.sort();
        assert_eq!(keys, ["agents", "mcpServers", "plugins", "skills", "tools"]);
    }

    #[test]
    fn mcp_tool_names_and_epochs() {
        assert_eq!(mcp_tool("mcp__mobile__tap"), Some(("mobile", "tap")));
        assert_eq!(mcp_tool("mcp__a-b__x__y"), Some(("a-b", "x__y")));
        assert_eq!(mcp_tool("mcp__x"), None);
        assert_eq!(mcp_tool("Bash"), None);
        let seconds = epoch_timestamp(1_798_018_000.0).map(|t| t.to_string());
        let millis = epoch_timestamp(1_798_018_000_000.0).map(|t| t.to_string());
        assert_eq!(seconds, millis);
        assert!(epoch_timestamp(-1.0).is_none());
    }

    #[test]
    fn an_interrupt_only_explains_its_own_error_result() {
        let result = json!({"type": "result", "subtype": "error_during_execution", "is_error": true, "errors": ["interrupted"]});
        let status = |parser: &mut Parser| {
            parser.line(&result).into_iter().find_map(|p| match p {
                Parsed::Event(SessionEvent::TurnEnded(end)) => Some(end.status),
                _ => None,
            })
        };
        let mut p = parser(false);
        assert_eq!(status(&mut p), Some(TurnStatus::Failed));
        p.interrupt_sent();
        assert_eq!(status(&mut p), Some(TurnStatus::Interrupted));
        // The next turn starts without it.
        assert_eq!(status(&mut p), Some(TurnStatus::Failed));
    }

    /// A copied session's totals: what the earlier one used is left out when they include it.
    #[test]
    fn totals_of_a_copied_session_leave_out_the_earlier_one() {
        let earlier = TokenCounts {
            input_uncached: 100,
            output: 10,
            ..TokenCounts::default()
        };
        let counted = |tokens: u64, model_cost: f64| {
            let mut parser = Parser::new(SessionId::new("s"), PathBuf::from("/w"), None, false)
                .copied(Some(earlier));
            let message = json!({
                "type": "result", "subtype": "success", "is_error": false, "total_cost_usd": 0.5,
                "modelUsage": { "m": { "inputTokens": tokens, "outputTokens": 30, "costUSD": model_cost } }
            });
            parser.line(&message).into_iter().find_map(|p| match p {
                Parsed::Event(SessionEvent::UsageTotals(totals)) => {
                    Some(totals.tokens.input_uncached)
                }
                _ => None,
            })
        };
        assert_eq!(counted(150, 0.5), Some(50), "the whole conversation's");
        assert_eq!(counted(150, 0.2), Some(150), "this session's alone");
    }

    #[test]
    fn denials_are_recorded_once() {
        let mut p = parser(false);
        let denied = json!({"type": "system", "subtype": "permission_denied", "tool_name": "WebFetch", "tool_use_id": "toolu_1", "message": "not allowed", "uuid": "u", "session_id": "8d0c"});
        assert_eq!(p.line(&denied).len(), 1);
        let result = json!({"type": "result", "subtype": "success", "is_error": false, "permission_denials": [
            {"tool_name": "WebFetch", "tool_use_id": "toolu_1", "tool_input": {}},
            {"tool_name": "Bash", "tool_use_id": "toolu_2", "tool_input": {}}
        ]});
        let denials = p
            .line(&result)
            .into_iter()
            .filter(|p| matches!(p, Parsed::Step { payload: StepPayload::Lifecycle { event, .. }, .. } if event == lifecycle::APPROVAL_DENIED))
            .count();
        assert_eq!(denials, 1);
    }
}
