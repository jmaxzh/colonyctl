//! Lenient parsing of `codex app-server` messages into steps and session events
//! (parser `codex-app-server/1`).
//!
//! Only the fields qarig uses are read; everything else stays in the raw archive. A
//! known notification that does not have the expected shape becomes an `error` step with
//! code `parse_error`; unknown notifications are skipped. Nothing here fails a session.
//!
//! Field names follow the app-server JSON Schema of Codex 0.179.0 (`ServerNotification`,
//! `ServerRequest`, `ThreadItem`).

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use qarig_protocol::Timestamp;
use qarig_protocol::domain::RuntimeId;
use qarig_protocol::ids::{SessionId, TurnId};
use qarig_protocol::node::NoticeLevel;
use qarig_protocol::steps::{
    FileChangeKind, PlanEntry, PlanEntryStatus, StepPayload, ToolKind, ToolStatus, lifecycle,
};
use qarig_protocol::usage::{CreditsSnapshot, CumulativeUsage, RateLimitSnapshot, TokenCounts};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use crate::approval::{AgentRequest, Decision};
use crate::io::{Notice, SessionEvent, TurnEnd, TurnStatus, VerdictOutcome};

/// The parser version recorded on every step.
pub(crate) const PARSER_VERSION: &str = "codex-app-server/1";

/// The notifications [`Parser::notification`] reads; the rest (output deltas and the
/// like) are kept in the raw archive only and never queued for it.
const READ_NOTIFICATIONS: &[&str] = &[
    "turn/started",
    "turn/completed",
    "item/started",
    "item/completed",
    "turn/plan/updated",
    "thread/tokenUsage/updated",
    "account/rateLimits/updated",
    "error",
    "warning",
    "configWarning",
    "deprecationNotice",
    "guardianWarning",
    "windows/worldWritableWarning",
];

/// Whether [`Parser::notification`] reads notifications of `method`.
pub(crate) fn is_read(method: &str) -> bool {
    READ_NOTIFICATIONS.contains(&method)
}

/// What one message turned into.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Parsed {
    /// A step of the given turn.
    Step {
        /// The vendor's turn id.
        turn_id: Option<TurnId>,
        /// What happened.
        payload: StepPayload,
    },
    /// Any other session event.
    Event(SessionEvent),
    /// A turn started (bookkeeping for `interrupt`).
    TurnStarted(String),
    /// A turn ended (bookkeeping for `interrupt`); its `TurnEnded` event follows.
    TurnCompleted(String),
}

/// Turns notifications into steps and events. Keeps what spans messages: the turn's
/// final message (the verdict), token totals, and the files of file-change items (for
/// approvals, which name only the item).
#[derive(Debug, Clone)]
pub(crate) struct Parser {
    session_id: SessionId,
    cwd: PathBuf,
    model: Option<String>,
    verdict: bool,
    file_items: HashMap<String, Vec<PathBuf>>,
    last_message: Option<String>,
    final_answer: Option<String>,
    total: Option<TokenCounts>,
    /// The latest cumulative totals of each thread (the session's and its sub-agents'),
    /// with the vendor's totals object.
    threads: HashMap<String, (TokenCounts, Value)>,
    turn_base: TokenCounts,
    /// What the thread this one is a copy of had used: Codex goes on counting from there.
    copied: TokenCounts,
    /// A copy whose first turn has not started: Codex says where its counting starts.
    counting_from: bool,
}

impl Parser {
    /// A parser for a session; `verdict` is whether the turn's final message is the
    /// verdict.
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
            file_items: HashMap::new(),
            last_message: None,
            final_answer: None,
            total: None,
            threads: HashMap::new(),
            turn_base: TokenCounts::default(),
            copied: TokenCounts::default(),
            counting_from: false,
        }
    }

    /// For a copy of an earlier thread: `usage` is what that had used, if Codex does not say
    /// it before the first turn, as Codex 0.180 does.
    pub(crate) fn copied(mut self, copied: bool, usage: Option<TokenCounts>) -> Self {
        self.counting_from = copied;
        if copied {
            self.copied = usage.unwrap_or_default();
        }
        self
    }

    /// The files a file-change item touches, as far as its `item/started` said.
    pub(crate) fn file_change_paths(&self, item_id: &str) -> Vec<PathBuf> {
        self.file_items.get(item_id).cloned().unwrap_or_default()
    }

    /// Parses one notification.
    ///
    /// Codex may run sub-agents in the same app-server, each in its own thread. Only the
    /// session's own thread (the job's) has turns that start and end the job, steps and
    /// the verdict; of other threads only the token use counts, everything else stays in
    /// the raw archive.
    pub(crate) fn notification(&mut self, method: &str, params: &Value) -> Vec<Parsed> {
        if let Some(thread) = params.get("threadId").and_then(Value::as_str)
            && thread != self.session_id.as_str()
        {
            return match method {
                "thread/tokenUsage/updated" => self
                    .token_usage(thread, params)
                    .unwrap_or_else(|e| vec![parse_error(method, &e)]),
                _ => Vec::new(),
            };
        }
        let main = self.session_id.as_str().to_owned();
        let result = match method {
            "turn/started" => self.turn_started(params),
            "turn/completed" => self.turn_completed(params),
            "item/started" => self.item(params, false),
            "item/completed" => self.item(params, true),
            "turn/plan/updated" => plan(params),
            "thread/tokenUsage/updated" => self.token_usage(&main, params),
            "account/rateLimits/updated" => rate_limits_event(params),
            "error" => error(params),
            "warning"
            | "configWarning"
            | "deprecationNotice"
            | "guardianWarning"
            | "windows/worldWritableWarning" => Ok(warning(method, params)),
            _ => Ok(Vec::new()),
        };
        result.unwrap_or_else(|e| vec![parse_error(method, &e)])
    }

    fn turn_started(&mut self, params: &Value) -> Result<Vec<Parsed>, String> {
        let p: TurnNotification = parse(params)?;
        self.last_message = None;
        self.final_answer = None;
        self.counting_from = false;
        self.turn_base = self.total.unwrap_or_default();
        Ok(vec![
            Parsed::TurnStarted(p.turn.id.clone()),
            step(
                Some(&p.turn.id),
                StepPayload::Lifecycle {
                    event: lifecycle::TURN_STARTED.to_owned(),
                    text: None,
                },
            ),
        ])
    }

    fn turn_completed(&mut self, params: &Value) -> Result<Vec<Parsed>, String> {
        let p: TurnNotification = parse(params)?;
        let turn = p.turn;
        let mut out = Vec::new();
        if let Some(total) = self.total {
            let tokens = minus(total, self.turn_base);
            if tokens.total() > 0 {
                out.push(step(
                    Some(&turn.id),
                    StepPayload::Usage {
                        tokens,
                        model: self.model.clone(),
                    },
                ));
            }
            self.turn_base = total;
        }
        if self.verdict {
            let message = self
                .final_answer
                .take()
                .or_else(|| self.last_message.take());
            out.push(Parsed::Event(SessionEvent::Verdict(VerdictOutcome::parse(
                message.as_deref(),
            ))));
        }
        let error_code = turn
            .error
            .as_ref()
            .and_then(|e| error_code(&e.codex_error_info));
        let status = match turn.status.as_str() {
            "completed" => TurnStatus::Completed,
            "interrupted" => TurnStatus::Interrupted,
            _ if error_code.as_deref() == Some("usageLimitExceeded") => TurnStatus::QuotaExhausted,
            _ => TurnStatus::Failed,
        };
        out.push(step(
            Some(&turn.id),
            StepPayload::Lifecycle {
                event: lifecycle::TURN_COMPLETED.to_owned(),
                text: Some(turn.status.clone()),
            },
        ));
        out.push(Parsed::TurnCompleted(turn.id.clone()));
        out.push(Parsed::Event(SessionEvent::TurnEnded(TurnEnd {
            turn_id: Some(TurnId::new(turn.id)),
            status,
            error: turn.error.map(|e| e.message),
        })));
        self.last_message = None;
        self.final_answer = None;
        Ok(out)
    }

    fn item(&mut self, params: &Value, completed: bool) -> Result<Vec<Parsed>, String> {
        let p: ItemNotification = parse(params)?;
        let turn = p.turn_id.as_deref();
        let kind = p
            .item
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let mut out = Vec::new();
        match (kind, completed) {
            ("agentMessage", true) => {
                let item: AgentMessageItem = parse(&p.item)?;
                if item.phase.as_deref() == Some("final_answer") {
                    self.final_answer = Some(item.text.clone());
                }
                self.last_message = Some(item.text.clone());
                out.push(step(
                    turn,
                    StepPayload::Message {
                        markdown: item.text,
                    },
                ));
            }
            ("reasoning", true) => {
                let item: ReasoningItem = parse(&p.item)?;
                let parts = if item.summary.is_empty() {
                    item.content
                } else {
                    item.summary
                };
                let text = parts.join("\n");
                if !text.trim().is_empty() {
                    out.push(step(turn, StepPayload::Thinking { text }));
                }
            }
            ("commandExecution", false) => {
                let item: CommandItem = parse(&p.item)?;
                out.push(step(
                    turn,
                    StepPayload::ToolCall {
                        call_id: item.id,
                        tool_kind: ToolKind::Command,
                        title: item.command.clone(),
                        input: json!({ "command": item.command, "cwd": item.cwd }),
                        status: ToolStatus::InProgress,
                        mcp_server: None,
                    },
                ));
            }
            ("commandExecution", true) => {
                let item: CommandItem = parse(&p.item)?;
                out.push(step(
                    turn,
                    StepPayload::ToolResult {
                        call_id: item.id,
                        status: tool_status(item.status.as_deref()),
                        output: item.aggregated_output.unwrap_or_default(),
                        exit_code: item.exit_code,
                        duration_ms: item.duration_ms,
                    },
                ));
            }
            ("fileChange", false) => {
                let item: FileChangeItem = parse(&p.item)?;
                // A move touches both paths.
                let paths: Vec<PathBuf> = item
                    .changes
                    .iter()
                    .flat_map(|c| {
                        let moved = c.kind.get("move_path").and_then(Value::as_str);
                        std::iter::once(c.path.as_str()).chain(moved)
                    })
                    .map(PathBuf::from)
                    .collect();
                let shown: Vec<String> = item
                    .changes
                    .iter()
                    .map(|c| self.relative(&c.path))
                    .collect();
                self.file_items.insert(item.id.clone(), paths);
                out.push(step(
                    turn,
                    StepPayload::ToolCall {
                        call_id: item.id,
                        tool_kind: ToolKind::FileEdit,
                        title: format!("edit {}", shown.join(", ")),
                        input: json!({ "paths": shown }),
                        status: ToolStatus::InProgress,
                        mcp_server: None,
                    },
                ));
            }
            ("fileChange", true) => {
                let item: FileChangeItem = parse(&p.item)?;
                let status = tool_status(item.status.as_deref());
                if status == ToolStatus::Completed {
                    for change in &item.changes {
                        out.push(step(turn, self.file_change(change)));
                    }
                }
                out.push(step(
                    turn,
                    StepPayload::ToolResult {
                        call_id: item.id,
                        status,
                        output: String::new(),
                        exit_code: None,
                        duration_ms: None,
                    },
                ));
            }
            ("mcpToolCall", false) => {
                let item: McpItem = parse(&p.item)?;
                out.push(step(
                    turn,
                    StepPayload::ToolCall {
                        call_id: item.id,
                        tool_kind: ToolKind::Mcp,
                        title: format!("{}.{}", item.server, item.tool),
                        input: item.arguments,
                        status: ToolStatus::InProgress,
                        mcp_server: Some(item.server),
                    },
                ));
            }
            ("mcpToolCall", true) => {
                let item: McpItem = parse(&p.item)?;
                let output = match (&item.error, &item.result) {
                    (Some(error), _) => error.message.clone(),
                    (None, Some(result)) => mcp_result_text(result),
                    (None, None) => String::new(),
                };
                out.push(step(
                    turn,
                    StepPayload::ToolResult {
                        call_id: item.id,
                        status: tool_status(item.status.as_deref()),
                        output,
                        exit_code: None,
                        duration_ms: item.duration_ms,
                    },
                ));
            }
            ("webSearch", false) => {
                let item: WebSearchItem = parse(&p.item)?;
                out.push(step(
                    turn,
                    StepPayload::ToolCall {
                        call_id: item.id,
                        tool_kind: ToolKind::Web,
                        title: item.query.clone(),
                        input: json!({ "query": item.query }),
                        status: ToolStatus::InProgress,
                        mcp_server: None,
                    },
                ));
            }
            ("webSearch", true) => {
                let item: WebSearchItem = parse(&p.item)?;
                out.push(step(
                    turn,
                    StepPayload::ToolResult {
                        call_id: item.id,
                        status: ToolStatus::Completed,
                        output: String::new(),
                        exit_code: None,
                        duration_ms: None,
                    },
                ));
            }
            ("dynamicToolCall", false) => {
                let item: DynamicItem = parse(&p.item)?;
                out.push(step(
                    turn,
                    StepPayload::ToolCall {
                        call_id: item.id,
                        tool_kind: ToolKind::Other,
                        title: item.tool,
                        input: item.arguments,
                        status: ToolStatus::InProgress,
                        mcp_server: None,
                    },
                ));
            }
            ("dynamicToolCall", true) => {
                let item: DynamicItem = parse(&p.item)?;
                let status = match (item.success, item.status.as_deref()) {
                    (Some(false), _) => ToolStatus::Failed,
                    (_, status) => tool_status(status),
                };
                out.push(step(
                    turn,
                    StepPayload::ToolResult {
                        call_id: item.id,
                        status,
                        output: String::new(),
                        exit_code: None,
                        duration_ms: item.duration_ms,
                    },
                ));
            }
            _ => {}
        }
        Ok(out)
    }

    /// The totals of `thread`; reported as the sum over all threads of the session.
    fn token_usage(&mut self, thread: &str, params: &Value) -> Result<Vec<Parsed>, String> {
        let p: TokenUsageNotification = parse(params)?;
        if self.counting_from && thread == self.session_id.as_str() {
            self.copied = p.token_usage.total.counts();
            return Ok(Vec::new());
        }
        let raw = params
            .get("tokenUsage")
            .and_then(|usage| usage.get("total"))
            .cloned()
            .unwrap_or(Value::Null);
        self.threads
            .insert(thread.to_owned(), (p.token_usage.total.counts(), raw));
        let tokens = self
            .threads
            .values()
            .fold(TokenCounts::default(), |sum, (counts, _)| sum + *counts);
        let tokens = tokens.since(&self.copied).unwrap_or(tokens);
        self.total = Some(tokens);
        let raw_usage_json = match self.threads.get(self.session_id.as_str()) {
            Some((_, raw)) if self.threads.len() == 1 => raw.clone(),
            _ => {
                let by_thread: serde_json::Map<String, Value> = self
                    .threads
                    .iter()
                    .map(|(id, (_, raw))| (id.clone(), raw.clone()))
                    .collect();
                json!({ "byThread": by_thread })
            }
        };
        Ok(vec![Parsed::Event(SessionEvent::UsageTotals(
            CumulativeUsage {
                session_id: Some(self.session_id.clone()),
                tokens,
                raw_usage_json,
            },
        ))])
    }

    fn file_change(&self, change: &FileUpdate) -> StepPayload {
        let kind = change
            .kind
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or("update");
        let move_path = change
            .kind
            .get("move_path")
            .and_then(Value::as_str)
            .filter(|p| !p.is_empty());
        let (path, previous_path, change_kind) = match (kind, move_path) {
            ("add", _) => (self.relative(&change.path), None, FileChangeKind::Added),
            ("delete", _) => (self.relative(&change.path), None, FileChangeKind::Deleted),
            (_, Some(to)) => (
                self.relative(to),
                Some(self.relative(&change.path)),
                FileChangeKind::Renamed,
            ),
            _ => (self.relative(&change.path), None, FileChangeKind::Modified),
        };
        let (additions, deletions) = match change_kind {
            FileChangeKind::Added => (Some(count(change.diff.lines().count())), Some(0)),
            FileChangeKind::Deleted => (None, None),
            _ => {
                let lines = || change.diff.lines();
                let added = lines()
                    .filter(|l| l.starts_with('+') && !l.starts_with("+++"))
                    .count();
                let removed = lines()
                    .filter(|l| l.starts_with('-') && !l.starts_with("---"))
                    .count();
                (Some(count(added)), Some(count(removed)))
            }
        };
        StepPayload::FileChange {
            path,
            change: change_kind,
            previous_path,
            additions,
            deletions,
        }
    }

    /// A path relative to the working directory when it lies inside it.
    fn relative(&self, path: &str) -> String {
        Path::new(path)
            .strip_prefix(&self.cwd)
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|_| path.to_owned())
    }
}

fn count(n: usize) -> u32 {
    u32::try_from(n).unwrap_or(u32::MAX)
}

fn minus(a: TokenCounts, b: TokenCounts) -> TokenCounts {
    TokenCounts {
        input_uncached: a.input_uncached.saturating_sub(b.input_uncached),
        cache_read: a.cache_read.saturating_sub(b.cache_read),
        cache_write: a.cache_write.saturating_sub(b.cache_write),
        output: a.output.saturating_sub(b.output),
        reasoning: match (a.reasoning, b.reasoning) {
            (Some(a), b) => Some(a.saturating_sub(b.unwrap_or(0))),
            (None, _) => None,
        },
    }
}

fn step(turn: Option<&str>, payload: StepPayload) -> Parsed {
    Parsed::Step {
        turn_id: turn.map(TurnId::new),
        payload,
    }
}

fn parse<T: DeserializeOwned>(value: &Value) -> Result<T, String> {
    T::deserialize(value).map_err(|e| e.to_string())
}

fn parse_error(method: &str, error: &str) -> Parsed {
    step(
        None,
        StepPayload::Error {
            message: format!("cannot parse `{method}`: {error}"),
            code: Some("parse_error".to_owned()),
        },
    )
}

/// The step for a line that is not a JSON-RPC message.
pub(crate) fn unparsable_line(error: &str) -> StepPayload {
    StepPayload::Error {
        message: format!("cannot parse a line from Codex: {error}"),
        code: Some("unparsable_line".to_owned()),
    }
}

fn tool_status(status: Option<&str>) -> ToolStatus {
    match status {
        Some("completed") => ToolStatus::Completed,
        Some("failed" | "declined") => ToolStatus::Failed,
        _ => ToolStatus::InProgress,
    }
}

fn mcp_result_text(result: &Value) -> String {
    let texts: Vec<&str> = result
        .get("content")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item.get("text").and_then(Value::as_str))
                .collect()
        })
        .unwrap_or_default();
    if texts.is_empty() {
        result.to_string()
    } else {
        texts.join("\n")
    }
}

fn error_code(info: &Value) -> Option<String> {
    match info {
        Value::String(code) => Some(code.clone()),
        Value::Object(members) => members.keys().next().cloned(),
        _ => None,
    }
}

fn plan(params: &Value) -> Result<Vec<Parsed>, String> {
    let p: PlanNotification = parse(params)?;
    let entries = p
        .plan
        .into_iter()
        .map(|entry| PlanEntry {
            content: entry.step,
            status: match entry.status.as_str() {
                "completed" => PlanEntryStatus::Completed,
                "inProgress" => PlanEntryStatus::InProgress,
                _ => PlanEntryStatus::Pending,
            },
        })
        .collect();
    Ok(vec![step(
        p.turn_id.as_deref(),
        StepPayload::Plan { entries },
    )])
}

fn error(params: &Value) -> Result<Vec<Parsed>, String> {
    let p: ErrorNotification = parse(params)?;
    let mut message = p.error.message;
    if p.will_retry {
        message.push_str(" (Codex retries)");
    }
    Ok(vec![step(
        p.turn_id.as_deref(),
        StepPayload::Error {
            message,
            code: error_code(&p.error.codex_error_info),
        },
    )])
}

fn warning(method: &str, params: &Value) -> Vec<Parsed> {
    let text = ["message", "summary"]
        .iter()
        .find_map(|key| params.get(*key).and_then(Value::as_str))
        .map(str::to_owned)
        .unwrap_or_else(|| method.to_owned());
    vec![Parsed::Event(SessionEvent::Notice(Notice {
        level: NoticeLevel::Warning,
        code: "codex_warning".to_owned(),
        message: text,
    }))]
}

/// `account/rateLimits/updated`: a sparse update. What it leaves out is `None` in the
/// snapshots, and whoever keeps them merges them into what is known.
fn rate_limits_event(params: &Value) -> Result<Vec<Parsed>, String> {
    let snapshot = params
        .get("rateLimits")
        .ok_or_else(|| "missing field `rateLimits`".to_owned())?;
    let (_, windows) = rate_limit_windows(snapshot, is_main_limit(snapshot), Timestamp::now())?;
    Ok(windows
        .into_iter()
        .map(|w| Parsed::Event(SessionEvent::RateLimit(w)))
        .collect())
}

/// The id of Codex's main limit; others are limits of their own, for example of a model.
const MAIN_LIMIT_ID: &str = "codex";

/// Whether a Codex `RateLimitSnapshot` is of the account's main limit, by its `limitId`.
pub(crate) fn is_main_limit(snapshot: &Value) -> bool {
    snapshot["limitId"]
        .as_str()
        .is_none_or(|id| id.is_empty() || id == MAIN_LIMIT_ID)
}

/// The windows of a Codex `RateLimitSnapshot`, and its plan. Each carries what the snapshot
/// says about the account: its credits and whether it reached its spending limit. The
/// spending limit itself (`individualLimit`) becomes a window named `spend`; a snapshot
/// without any window that still says something about the account becomes one named
/// `account`.
pub(crate) fn rate_limit_windows(
    snapshot: &Value,
    main: bool,
    observed_at: Timestamp,
) -> Result<(Option<String>, Vec<RateLimitSnapshot>), String> {
    let s: WireRateLimits = parse(snapshot)?;
    let credits = s.credits.as_ref().and_then(|c| {
        Some(CreditsSnapshot {
            has_credits: c["hasCredits"].as_bool()?,
            unlimited: c["unlimited"].as_bool().unwrap_or(false),
        })
    });
    // Older versions name the reason only. `rate_limit_reached` is a used-up window.
    let spend_limit_reached = s.spend_control_reached.or_else(|| {
        s.rate_limit_reached_type
            .as_deref()
            .is_some_and(|reason| reason.ends_with("_usage_limit_reached"))
            .then_some(true)
    });
    let timestamp = |seconds: i64| {
        seconds
            .checked_mul(1000)
            .and_then(|ms| Timestamp::from_unix_millis(ms).ok())
    };
    let prefix = s
        .limit_id
        .filter(|id| !id.is_empty() && id != MAIN_LIMIT_ID);
    let window = |name: &str, used_percent, minutes: Option<u64>, resets_at| RateLimitSnapshot {
        runtime: RuntimeId::Codex,
        limit_id: match &prefix {
            Some(prefix) => format!("{prefix}/{name}"),
            None => name.to_owned(),
        },
        plan: s.plan_type.clone(),
        window_minutes: minutes.and_then(|m| u32::try_from(m).ok()),
        used: None,
        limit: None,
        used_percent,
        resets_at,
        observed_at,
        status: None,
        credits,
        spend_limit_reached,
        main: Some(main),
    };
    let mut windows = Vec::new();
    for (name, wire) in [("primary", s.primary), ("secondary", s.secondary)] {
        if let Some(wire) = wire {
            windows.push(window(
                name,
                Some(wire.used_percent),
                wire.window_duration_mins,
                wire.resets_at.and_then(timestamp),
            ));
        }
    }
    if let Some(limit) = s.individual_limit.filter(Value::is_object) {
        windows.push(window(
            "spend",
            limit["remainingPercent"].as_f64().map(|p| 100.0 - p),
            None,
            limit["resetsAt"].as_i64().and_then(timestamp),
        ));
    } else if windows.is_empty() && (credits.is_some() || spend_limit_reached.is_some()) {
        windows.push(window("account", None, None, None));
    }
    Ok((s.plan_type, windows))
}

/// How the answer to a server request is written.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Reply {
    /// v2 approvals: `{"decision": "accept" | "decline"}`.
    Decision,
    /// v1 approvals: `{"decision": "approved" | "denied"}`.
    ReviewDecision,
    /// `item/permissions/requestApproval`: the requested profile, or nothing.
    Permissions(Value),
    /// `item/tool/requestUserInput`: no answers.
    UserInput,
    /// `mcpServer/elicitation/request`: declined.
    Elicitation,
    /// `item/tool/call`: qarig registers no dynamic tools.
    DynamicTool,
    /// Anything else: a JSON-RPC error.
    Unsupported,
}

/// Maps a server request to an [`AgentRequest`] and how to answer it.
pub(crate) fn server_request(
    method: &str,
    params: &Value,
    parser: &Parser,
) -> (AgentRequest, Reply) {
    let text = |key: &str| params.get(key).and_then(Value::as_str).map(str::to_owned);
    match method {
        "item/commandExecution/requestApproval" => (
            AgentRequest::Command {
                command: text("command").unwrap_or_default(),
                cwd: text("cwd").map(PathBuf::from),
                reason: text("reason"),
            },
            Reply::Decision,
        ),
        "execCommandApproval" => (
            AgentRequest::Command {
                command: params
                    .get("command")
                    .and_then(Value::as_array)
                    .map(|parts| {
                        parts
                            .iter()
                            .filter_map(Value::as_str)
                            .collect::<Vec<_>>()
                            .join(" ")
                    })
                    .unwrap_or_default(),
                cwd: text("cwd").map(PathBuf::from),
                reason: text("reason"),
            },
            Reply::ReviewDecision,
        ),
        "item/fileChange/requestApproval" => match text("grantRoot") {
            Some(root) => (
                AgentRequest::Permissions {
                    description: format!("write access to {root}"),
                },
                Reply::Decision,
            ),
            None => (
                AgentRequest::FileChange {
                    paths: parser.file_change_paths(&text("itemId").unwrap_or_default()),
                    reason: text("reason"),
                },
                Reply::Decision,
            ),
        },
        "applyPatchApproval" => match text("grantRoot") {
            Some(root) => (
                AgentRequest::Permissions {
                    description: format!("write access to {root}"),
                },
                Reply::ReviewDecision,
            ),
            None => (
                AgentRequest::FileChange {
                    paths: params
                        .get("fileChanges")
                        .and_then(Value::as_object)
                        .map(|changes| changes.keys().map(PathBuf::from).collect())
                        .unwrap_or_default(),
                    reason: text("reason"),
                },
                Reply::ReviewDecision,
            ),
        },
        "item/permissions/requestApproval" => {
            let requested = params
                .get("permissions")
                .cloned()
                .unwrap_or_else(|| json!({}));
            (
                AgentRequest::Permissions {
                    description: requested.to_string(),
                },
                Reply::Permissions(requested),
            )
        }
        "item/tool/requestUserInput" => (
            AgentRequest::Question {
                prompt: params
                    .get("questions")
                    .and_then(Value::as_array)
                    .map(|questions| {
                        questions
                            .iter()
                            .filter_map(|q| q.get("question").and_then(Value::as_str))
                            .collect::<Vec<_>>()
                            .join("\n")
                    })
                    .unwrap_or_default(),
            },
            Reply::UserInput,
        ),
        "mcpServer/elicitation/request" => (
            AgentRequest::Question {
                prompt: text("message").unwrap_or_default(),
            },
            Reply::Elicitation,
        ),
        "item/tool/call" => (
            AgentRequest::Other {
                method: method.to_owned(),
            },
            Reply::DynamicTool,
        ),
        _ => (
            AgentRequest::Other {
                method: method.to_owned(),
            },
            Reply::Unsupported,
        ),
    }
}

impl Reply {
    /// The result to send, or `None` when the request is answered with an error.
    pub(crate) fn result(&self, decision: &Decision) -> Option<Value> {
        let allowed = decision.is_allowed();
        match self {
            Self::Decision => {
                Some(json!({ "decision": if allowed { "accept" } else { "decline" } }))
            }
            Self::ReviewDecision => {
                Some(json!({ "decision": if allowed { "approved" } else { "denied" } }))
            }
            Self::Permissions(requested) => Some(json!({
                "permissions": if allowed { requested.clone() } else { json!({}) },
                "scope": "turn",
            })),
            Self::UserInput => Some(json!({ "answers": {} })),
            Self::Elicitation => Some(json!({ "action": "decline" })),
            Self::DynamicTool => Some(json!({ "contentItems": [], "success": false })),
            Self::Unsupported => None,
        }
    }
}

/// A short description of a request and its answer, for the step that records it.
pub(crate) fn describe(request: &AgentRequest, decision: &Decision) -> String {
    let what = match request {
        AgentRequest::Command { command, .. } => format!("command `{command}`"),
        AgentRequest::FileChange { paths, .. } => {
            let paths: Vec<String> = paths.iter().map(|p| p.display().to_string()).collect();
            format!("file change {}", paths.join(", "))
        }
        AgentRequest::McpToolCall { server, tool } => format!("MCP tool {server}.{tool}"),
        AgentRequest::Permissions { description } => format!("permissions {description}"),
        AgentRequest::Question { prompt } => format!("question {prompt}"),
        AgentRequest::Other { method } => format!("request `{method}`"),
    };
    match decision {
        Decision::Deny { reason } => format!("{what}: denied, {reason}"),
        _ => format!("{what}: allowed"),
    }
}

// Wire types: only the fields qarig reads. Unknown fields are ignored here and kept
// in the raw archive.

#[derive(Deserialize)]
struct TurnNotification {
    turn: WireTurn,
}

#[derive(Deserialize)]
struct WireTurn {
    id: String,
    #[serde(default)]
    status: String,
    #[serde(default)]
    error: Option<WireTurnError>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct WireTurnError {
    #[serde(default)]
    message: String,
    #[serde(default)]
    codex_error_info: Value,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ItemNotification {
    item: Value,
    #[serde(default)]
    turn_id: Option<String>,
}

#[derive(Deserialize)]
struct AgentMessageItem {
    #[serde(default)]
    text: String,
    #[serde(default)]
    phase: Option<String>,
}

#[derive(Deserialize)]
struct ReasoningItem {
    #[serde(default)]
    summary: Vec<String>,
    #[serde(default)]
    content: Vec<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CommandItem {
    id: String,
    #[serde(default)]
    command: String,
    #[serde(default)]
    cwd: Option<String>,
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    aggregated_output: Option<String>,
    #[serde(default)]
    exit_code: Option<i32>,
    #[serde(default)]
    duration_ms: Option<u64>,
}

#[derive(Deserialize)]
struct FileChangeItem {
    id: String,
    #[serde(default)]
    changes: Vec<FileUpdate>,
    #[serde(default)]
    status: Option<String>,
}

#[derive(Deserialize)]
struct FileUpdate {
    path: String,
    #[serde(default)]
    kind: Value,
    #[serde(default)]
    diff: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct McpItem {
    id: String,
    #[serde(default)]
    server: String,
    #[serde(default)]
    tool: String,
    #[serde(default)]
    arguments: Value,
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    result: Option<Value>,
    #[serde(default)]
    error: Option<WireMcpError>,
    #[serde(default)]
    duration_ms: Option<u64>,
}

#[derive(Deserialize)]
struct WireMcpError {
    #[serde(default)]
    message: String,
}

#[derive(Deserialize)]
struct WebSearchItem {
    id: String,
    #[serde(default)]
    query: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct DynamicItem {
    id: String,
    #[serde(default)]
    tool: String,
    #[serde(default)]
    arguments: Value,
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    success: Option<bool>,
    #[serde(default)]
    duration_ms: Option<u64>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PlanNotification {
    #[serde(default)]
    turn_id: Option<String>,
    plan: Vec<WirePlanStep>,
}

#[derive(Deserialize)]
struct WirePlanStep {
    step: String,
    #[serde(default)]
    status: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ErrorNotification {
    error: WireTurnError,
    #[serde(default)]
    turn_id: Option<String>,
    #[serde(default)]
    will_retry: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct TokenUsageNotification {
    token_usage: WireTokenUsage,
}

#[derive(Deserialize)]
struct WireTokenUsage {
    total: WireTokens,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct WireTokens {
    #[serde(default)]
    input_tokens: u64,
    #[serde(default)]
    cached_input_tokens: u64,
    #[serde(default)]
    output_tokens: u64,
    #[serde(default)]
    reasoning_output_tokens: Option<u64>,
}

impl WireTokens {
    /// Codex's `inputTokens` include cached tokens.
    fn counts(&self) -> TokenCounts {
        TokenCounts {
            input_uncached: self.input_tokens.saturating_sub(self.cached_input_tokens),
            cache_read: self.cached_input_tokens,
            cache_write: 0,
            output: self.output_tokens,
            reasoning: self.reasoning_output_tokens,
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct WireRateLimits {
    #[serde(default)]
    limit_id: Option<String>,
    #[serde(default)]
    plan_type: Option<String>,
    #[serde(default)]
    primary: Option<WireWindow>,
    #[serde(default)]
    secondary: Option<WireWindow>,
    /// `{hasCredits, unlimited, balance}`; read leniently, like the rest about the account.
    #[serde(default)]
    credits: Option<Value>,
    /// The account's spending limit: `{remainingPercent, resetsAt, ...}`.
    #[serde(default)]
    individual_limit: Option<Value>,
    #[serde(default)]
    spend_control_reached: Option<bool>,
    #[serde(default)]
    rate_limit_reached_type: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct WireWindow {
    used_percent: f64,
    #[serde(default)]
    window_duration_mins: Option<u64>,
    #[serde(default)]
    resets_at: Option<i64>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::approval::ApprovalPolicy;
    use qarig_protocol::domain::Permissions;

    /// Feeds a fixture (one JSON-RPC message per line, `#` lines are comments) through
    /// the parser.
    fn replay(parser: &mut Parser, fixture: &str) -> Vec<Parsed> {
        let mut out = Vec::new();
        for line in fixture
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty() && !l.starts_with('#'))
        {
            match serde_json::from_str::<Value>(line) {
                Ok(message) => {
                    let method = message["method"].as_str().unwrap_or_default().to_owned();
                    let params = message.get("params").cloned().unwrap_or(Value::Null);
                    out.extend(parser.notification(&method, &params));
                }
                Err(e) => out.push(step(None, unparsable_line(&e.to_string()))),
            }
        }
        out
    }

    fn parser(verdict: bool) -> Parser {
        Parser::new(
            SessionId::new("thr_1"),
            PathBuf::from("/work/app"),
            Some("gpt-6.2-sol".into()),
            verdict,
        )
    }

    fn payloads(parsed: &[Parsed]) -> Vec<&StepPayload> {
        parsed
            .iter()
            .filter_map(|p| match p {
                Parsed::Step { payload, .. } => Some(payload),
                _ => None,
            })
            .collect()
    }

    fn events(parsed: &[Parsed]) -> Vec<&SessionEvent> {
        parsed
            .iter()
            .filter_map(|p| match p {
                Parsed::Event(event) => Some(event),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn a_successful_turn() {
        let mut parser = parser(true);
        let parsed = replay(
            &mut parser,
            include_str!("../../tests/fixtures/codex/turn-success.ndjson"),
        );
        let steps = payloads(&parsed);

        assert!(matches!(parsed[0], Parsed::TurnStarted(ref id) if id == "turn_1"));
        assert!(
            matches!(steps[0], StepPayload::Lifecycle { event, .. } if event == lifecycle::TURN_STARTED)
        );
        assert!(
            matches!(steps[1], StepPayload::Thinking { text } if text == "Looking at the login page.\nPlanning the test.")
        );
        assert!(matches!(
            steps[2],
            StepPayload::Plan { entries } if entries.len() == 2 && entries[0].status == PlanEntryStatus::Completed
        ));
        let StepPayload::ToolCall {
            call_id,
            tool_kind,
            title,
            status,
            ..
        } = steps[3]
        else {
            panic!("{:?}", steps[3]);
        };
        assert_eq!(
            (call_id.as_str(), *tool_kind, title.as_str(), *status),
            (
                "call_1",
                ToolKind::Command,
                "npm test",
                ToolStatus::InProgress
            )
        );
        assert!(matches!(
            steps[4],
            StepPayload::ToolResult { call_id, status: ToolStatus::Completed, output, exit_code: Some(0), duration_ms: Some(1200) }
                if call_id == "call_1" && output == "12 passing\n"
        ));
        assert!(
            matches!(steps[5], StepPayload::ToolCall { tool_kind: ToolKind::FileEdit, input, .. } if input["paths"][0] == "notes/result.md")
        );
        assert_eq!(
            parser.file_change_paths("fc_1"),
            vec![
                PathBuf::from("/work/app/notes/result.md"),
                PathBuf::from("/work/app/src/old.rs"),
                PathBuf::from("/work/app/src/new.rs")
            ]
        );
        assert!(matches!(
            steps[6],
            StepPayload::FileChange { path, change: FileChangeKind::Added, additions: Some(2), .. } if path == "notes/result.md"
        ));
        assert!(matches!(
            steps[7],
            StepPayload::FileChange { path, change: FileChangeKind::Renamed, previous_path: Some(prev), additions: Some(1), deletions: Some(1) }
                if path == "src/new.rs" && prev == "src/old.rs"
        ));
        assert!(
            matches!(steps[8], StepPayload::ToolResult { call_id, status: ToolStatus::Completed, .. } if call_id == "fc_1")
        );
        assert!(
            matches!(steps[9], StepPayload::ToolCall { tool_kind: ToolKind::Mcp, mcp_server: Some(s), title, .. } if s == "mobile" && title == "mobile.tap")
        );
        assert!(matches!(steps[10], StepPayload::ToolResult { output, .. } if output == "tapped"));
        assert!(
            matches!(steps[11], StepPayload::Message { markdown } if markdown.starts_with("{\"verdict\""))
        );
        // Usage of the turn: totals minus nothing before.
        let StepPayload::Usage { tokens, model } = steps[12] else {
            panic!("{:?}", steps[12]);
        };
        assert_eq!(model.as_deref(), Some("gpt-6.2-sol"));
        assert_eq!(
            (
                tokens.input_uncached,
                tokens.cache_read,
                tokens.output,
                tokens.reasoning
            ),
            (13760, 13432, 137, Some(64))
        );
        assert!(
            matches!(steps[13], StepPayload::Lifecycle { event, text: Some(t) } if event == lifecycle::TURN_COMPLETED && t == "completed")
        );

        let evs = events(&parsed);
        assert!(
            matches!(evs[0], SessionEvent::UsageTotals(u) if u.tokens.input_uncached == 1000 && u.raw_usage_json["inputTokens"] == 1500)
        );
        assert!(
            matches!(evs[1], SessionEvent::UsageTotals(u) if u.tokens.total() == 13760 + 13432 + 137)
        );
        assert!(
            matches!(evs[2], SessionEvent::RateLimit(r) if r.limit_id == "primary" && r.window_minutes == Some(300))
        );
        assert!(
            matches!(evs[3], SessionEvent::RateLimit(r) if r.limit_id == "secondary" && r.plan.as_deref() == Some("pro"))
        );
        assert!(matches!(
            evs[4],
            SessionEvent::Verdict(VerdictOutcome::Reported(report)) if report.summary == "login works"
        ));
        assert!(matches!(
            evs[5],
            SessionEvent::TurnEnded(TurnEnd { status: TurnStatus::Completed, turn_id: Some(id), error: None }) if id.as_str() == "turn_1"
        ));
        assert!(matches!(
            parsed.last(),
            Some(Parsed::Event(SessionEvent::TurnEnded(_)))
        ));
        // Steps carry the turn id.
        assert!(
            parsed
                .iter()
                .all(|p| !matches!(p, Parsed::Step { turn_id: None, .. }))
        );
    }

    #[test]
    fn failures_unknown_fields_and_broken_lines_are_not_fatal() {
        let mut parser = parser(true);
        let parsed = replay(
            &mut parser,
            include_str!("../../tests/fixtures/codex/turn-failed.ndjson"),
        );
        let steps = payloads(&parsed);
        assert!(matches!(
            steps[1],
            StepPayload::ToolResult {
                status: ToolStatus::Failed,
                exit_code: Some(1),
                ..
            }
        ));
        assert!(matches!(steps[2], StepPayload::Error { code: Some(c), .. } if c == "parse_error"));
        assert!(
            matches!(steps[3], StepPayload::Error { code: Some(c), .. } if c == "unparsable_line")
        );
        assert!(
            matches!(steps[4], StepPayload::Error { message, code: Some(c) } if c == "usageLimitExceeded" && message.contains("retries"))
        );
        let evs = events(&parsed);
        assert!(matches!(evs[0], SessionEvent::Notice(n) if n.message == "Model is deprecated"));
        assert!(matches!(
            evs[1],
            SessionEvent::Verdict(VerdictOutcome::Missing)
        ));
        assert!(matches!(
            evs[2],
            SessionEvent::TurnEnded(TurnEnd { status: TurnStatus::QuotaExhausted, error: Some(e), .. }) if e == "You've hit your usage limit."
        ));
        // A later turn is parsed normally and its interruption reported.
        let parsed = replay(
            &mut parser,
            r#"{"method":"turn/started","params":{"threadId":"thr_1","turn":{"id":"turn_2","items":[],"status":"inProgress"}}}
               {"method":"turn/completed","params":{"threadId":"thr_1","turn":{"id":"turn_2","items":[],"status":"interrupted"}}}"#,
        );
        assert!(matches!(
            events(&parsed)[1],
            SessionEvent::TurnEnded(TurnEnd {
                status: TurnStatus::Interrupted,
                ..
            })
        ));
    }

    #[test]
    fn server_requests_are_answered_from_the_policy() {
        let mut parser = parser(false);
        let _ = replay(
            &mut parser,
            r#"{"method":"item/started","params":{"threadId":"thr_1","turnId":"t","startedAtMs":1,"item":{"type":"fileChange","id":"fc_9","status":"inProgress","changes":[{"path":"/work/app/a.txt","kind":{"type":"add"},"diff":"x"}]}}}"#,
        );
        let policy = ApprovalPolicy::new(
            Permissions::WorkspaceWrite,
            std::env::temp_dir(),
            ["mobile".to_owned()],
        );
        let answer = |method: &str, params: Value| {
            let (request, reply) = server_request(method, &params, &parser);
            let decision = policy.decide(&request);
            let text = describe(&request, &decision);
            (request, reply.result(&decision), text)
        };

        let (request, result, text) = answer(
            "item/commandExecution/requestApproval",
            json!({"threadId":"thr_1","turnId":"t","itemId":"c1","startedAtMs":1,"command":"curl example.test","reason":"network"}),
        );
        assert!(
            matches!(request, AgentRequest::Command { command, reason: Some(_), .. } if command == "curl example.test")
        );
        assert_eq!(result, Some(json!({"decision": "decline"})));
        assert!(text.contains("denied"));

        let (request, _, _) = answer(
            "item/fileChange/requestApproval",
            json!({"threadId":"thr_1","turnId":"t","itemId":"fc_9","startedAtMs":1}),
        );
        assert_eq!(
            request,
            AgentRequest::FileChange {
                paths: vec![PathBuf::from("/work/app/a.txt")],
                reason: None
            }
        );
        let (request, result, _) = answer(
            "item/fileChange/requestApproval",
            json!({"threadId":"thr_1","turnId":"t","itemId":"fc_9","startedAtMs":1,"grantRoot":"/"}),
        );
        assert!(matches!(request, AgentRequest::Permissions { .. }));
        assert_eq!(result, Some(json!({"decision": "decline"})));

        let (_, result, _) = answer(
            "execCommandApproval",
            json!({"callId":"c","conversationId":"thr_1","command":["ls"],"cwd":"/","parsedCmd":[]}),
        );
        assert_eq!(result, Some(json!({"decision": "denied"})));
        let (_, result, _) = answer(
            "item/permissions/requestApproval",
            json!({"permissions":{"network":{"enabled":true}}}),
        );
        assert_eq!(result, Some(json!({"permissions": {}, "scope": "turn"})));
        let (request, result, _) = answer(
            "item/tool/requestUserInput",
            json!({"threadId":"thr_1","turnId":"t","itemId":"q","questions":[{"id":"a","header":"h","question":"Which device?"}]}),
        );
        assert_eq!(
            request,
            AgentRequest::Question {
                prompt: "Which device?".into()
            }
        );
        assert_eq!(result, Some(json!({"answers": {}})));
        let (_, result, _) = answer(
            "mcpServer/elicitation/request",
            json!({"serverName":"mobile","threadId":"thr_1","message":"Log in?","mode":"url","url":"x","elicitationId":"e"}),
        );
        assert_eq!(result, Some(json!({"action": "decline"})));
        let (_, result, _) = answer("item/tool/call", json!({}));
        assert_eq!(result, Some(json!({"contentItems": [], "success": false})));
        let (_, result, _) = answer("account/chatgptAuthTokens/refresh", json!({}));
        assert_eq!(result, None);

        let full = ApprovalPolicy::new(Permissions::FullAccess, std::env::temp_dir(), []);
        let (request, reply) = server_request(
            "item/commandExecution/requestApproval",
            &json!({"command": "ls"}),
            &parser,
        );
        assert_eq!(
            reply.result(&full.decide(&request)),
            Some(json!({"decision": "accept"}))
        );
        let (request, reply) = server_request(
            "item/permissions/requestApproval",
            &json!({"permissions":{"network":{"enabled":true}}}),
            &parser,
        );
        assert_eq!(
            reply.result(&full.decide(&request)),
            Some(json!({"permissions": {"network": {"enabled": true}}, "scope": "turn"}))
        );
    }

    #[test]
    fn rate_limit_snapshots() {
        let snapshot = json!({
            "limitId": "codex_other",
            "planType": "plus",
            "primary": { "usedPercent": 42, "windowDurationMins": 300, "resetsAt": 1798000000 },
            "secondary": null,
            "credits": { "hasCredits": false, "unlimited": false }
        });
        assert!(!is_main_limit(&snapshot));
        let (plan, windows) = rate_limit_windows(&snapshot, false, Timestamp::now())
            .unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(plan.as_deref(), Some("plus"));
        assert_eq!(windows.len(), 1);
        assert_eq!(windows[0].limit_id, "codex_other/primary");
        assert_eq!(windows[0].used_percent, Some(42.0));
        assert_eq!(
            windows[0].resets_at.map(|t| t.unix_millis()),
            Some(1_798_000_000_000)
        );
        assert!(
            rate_limit_windows(
                &json!({"primary": {"usedPercent": "x"}}),
                true,
                Timestamp::now()
            )
            .is_err()
        );
        assert_eq!(windows[0].main, Some(false));
        assert_eq!(
            windows[0].credits,
            Some(CreditsSnapshot {
                has_credits: false,
                unlimited: false
            })
        );
        assert_eq!(windows[0].spend_limit_reached, None);
    }

    /// What a real account at its limit answered: used up, but with credits it still runs.
    #[test]
    fn an_account_on_credits() {
        let snapshot = json!({
            "limitId": "codex",
            "primary": { "usedPercent": 100, "windowDurationMins": 10080, "resetsAt": 1798000000 },
            "credits": { "hasCredits": true, "unlimited": false, "balance": "12" },
            "spendControlReached": false,
            "rateLimitReachedType": "rate_limit_reached"
        });
        assert!(is_main_limit(&snapshot));
        let (_, windows) =
            rate_limit_windows(&snapshot, true, Timestamp::now()).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(windows.len(), 1);
        assert_eq!(windows[0].used_percent, Some(100.0));
        assert_eq!(windows[0].credits.map(|c| c.has_credits), Some(true));
        assert_eq!(windows[0].spend_limit_reached, Some(false));
        assert_eq!(windows[0].main, Some(true));
    }

    #[test]
    fn the_spending_limit() {
        let read = |snapshot: Value| {
            rate_limit_windows(&snapshot, true, Timestamp::now())
                .unwrap_or_else(|e| panic!("{e}"))
                .1
        };
        // A version that does not say `spendControlReached`.
        let windows = read(json!({
            "primary": { "usedPercent": 20 },
            "individualLimit": { "limit": "50", "used": "50", "remainingPercent": 0, "resetsAt": 1798000000 },
            "rateLimitReachedType": "workspace_member_usage_limit_reached"
        }));
        assert_eq!(windows.len(), 2);
        assert!(windows.iter().all(|w| w.spend_limit_reached == Some(true)));
        assert_eq!(windows[1].limit_id, "spend");
        assert_eq!(windows[1].used_percent, Some(100.0));
        assert!(windows[1].resets_at.is_some());
        // An account without windows still says something.
        let windows = read(json!({ "credits": { "hasCredits": false, "unlimited": true } }));
        assert_eq!(windows.len(), 1);
        assert_eq!(windows[0].limit_id, "account");
        assert_eq!(windows[0].used_percent, None);
        assert_eq!(windows[0].credits.map(|c| c.unlimited), Some(true));
        // An update that says nothing about the account clears nothing.
        let windows = read(json!({ "primary": { "usedPercent": 5 }, "credits": null }));
        assert_eq!(
            (windows[0].credits, windows[0].spend_limit_reached),
            (None, None)
        );
        assert!(read(json!({})).is_empty());
    }

    /// A sub-agent's turn in its own thread neither ends the job's turn nor sets the
    /// verdict; its token use is added to the session's.
    #[test]
    fn sub_agent_threads_do_not_end_the_turn() {
        let mut parser = parser(true);
        let out = replay(
            &mut parser,
            r#"{"method":"turn/started","params":{"threadId":"thr_1","turn":{"id":"turn_1","items":[],"status":"inProgress"}}}
               {"method":"turn/started","params":{"threadId":"thr_sub","turn":{"id":"turn_s","items":[],"status":"inProgress"}}}
               {"method":"item/completed","params":{"threadId":"thr_sub","turnId":"turn_s","item":{"type":"agentMessage","id":"m_s","text":"{\"verdict\":\"failed\"}","phase":"final_answer"}}}
               {"method":"thread/tokenUsage/updated","params":{"threadId":"thr_1","turnId":"turn_1","tokenUsage":{"total":{"inputTokens":100,"cachedInputTokens":0,"outputTokens":10,"reasoningOutputTokens":0,"totalTokens":110}}}}
               {"method":"thread/tokenUsage/updated","params":{"threadId":"thr_sub","turnId":"turn_s","tokenUsage":{"total":{"inputTokens":50,"cachedInputTokens":0,"outputTokens":5,"reasoningOutputTokens":0,"totalTokens":55}}}}
               {"method":"turn/completed","params":{"threadId":"thr_sub","turn":{"id":"turn_s","items":[],"status":"completed"}}}"#,
        );
        assert!(!out.iter().any(|p| matches!(p, Parsed::TurnCompleted(_))));
        assert!(
            !out.iter()
                .any(|p| matches!(p, Parsed::TurnStarted(id) if id == "turn_s"))
        );
        assert!(
            !out.iter()
                .any(|p| matches!(p, Parsed::Event(SessionEvent::TurnEnded(_))))
        );
        assert!(
            !out.iter()
                .any(|p| matches!(p, Parsed::Event(SessionEvent::Verdict(_))))
        );
        assert!(
            !out.iter().any(
                |p| matches!(p, Parsed::Step { turn_id: Some(t), .. } if t.as_str() == "turn_s")
            )
        );
        let totals: Vec<&CumulativeUsage> = out
            .iter()
            .filter_map(|p| match p {
                Parsed::Event(SessionEvent::UsageTotals(t)) => Some(t),
                _ => None,
            })
            .collect();
        assert_eq!(totals.len(), 2);
        assert_eq!(totals[1].tokens.output, 15);
        assert_eq!(totals[1].session_id, Some(SessionId::new("thr_1")));
        assert!(totals[1].raw_usage_json["byThread"]["thr_sub"].is_object());

        let out = replay(
            &mut parser,
            r#"{"method":"turn/completed","params":{"threadId":"thr_1","turn":{"id":"turn_1","items":[],"status":"completed"}}}"#,
        );
        assert!(
            out.iter()
                .any(|p| matches!(p, Parsed::TurnCompleted(id) if id == "turn_1"))
        );
    }
}
