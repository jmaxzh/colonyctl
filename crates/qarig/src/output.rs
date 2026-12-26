//! What the CLI prints: the API's JSON with `--json`, short text for people otherwise.
//! Text produced by agents is marked as untrusted.

use std::fmt::Write as _;

use qarig_protocol::api::{
    AgentView, AttentionKind, AttentionView, DispatchResponse, JobActionResponse, JobView,
    NodeView, QuestionView, QuotaState, StepView, TaskView, TunnelState, WaitReason,
};
use qarig_protocol::domain::{JobFile, LocalChanges, LocalCode};
use qarig_protocol::steps::StepPayload;
use serde::Serialize;
use serde_json::Value;

use crate::failure::Failure;

/// Where results go.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Output {
    /// Whether `--json` was given.
    pub json: bool,
}

impl Output {
    /// Prints `value` as JSON on stdout.
    pub fn print_json(&self, value: &impl Serialize) {
        match serde_json::to_string_pretty(value) {
            Ok(text) => println!("{text}"),
            Err(e) => eprintln!("qarig: cannot print the result: {e}"),
        }
    }

    /// Prints a failure on stderr: the error JSON with `--json`, a line of text otherwise.
    pub fn print_failure(&self, failure: &Failure) {
        if self.json {
            match serde_json::to_string(&failure.to_json()) {
                Ok(text) => eprintln!("{text}"),
                Err(_) => eprintln!("{}", failure.error.message),
            }
        } else {
            eprintln!("qarig: {failure}");
            for line in failure_details(failure) {
                eprintln!("  {line}");
            }
        }
    }
}

/// The details of a failure that the text line leaves out: which requirement no node
/// meets, which agents exist, which field is wrong.
pub fn failure_details(failure: &Failure) -> Vec<String> {
    use qarig_protocol::api::{ErrorDetail, RequirementKind};
    match &failure.error.detail {
        ErrorDetail::UnsatisfiableRequirements { missing } => {
            let mut lines: Vec<String> = missing
                .iter()
                .map(|m| {
                    let nodes = if m.nodes_with_it.is_empty() {
                        "no node has it".to_owned()
                    } else {
                        format!(
                            "nodes with it: {}",
                            m.nodes_with_it
                                .iter()
                                .map(|n| n.as_str())
                                .collect::<Vec<_>>()
                                .join(", ")
                        )
                    };
                    format!("{} `{}`: {nodes}", wire(&m.requirement), m.value)
                })
                .collect();
            if missing
                .iter()
                .any(|m| m.requirement == RequirementKind::Workspace)
            {
                lines.push(
                    "the workspace (by default the current directory) must lie under a node's \
                     `workspace_roots` in node.toml; pass --workspace to choose another"
                        .to_owned(),
                );
            }
            lines
        }
        ErrorDetail::UnknownAgent { known, .. } => vec![if known.is_empty() {
            "no agents are defined (qarig.toml `[agents.<name>]`)".to_owned()
        } else {
            format!(
                "known agents: {}",
                known
                    .iter()
                    .map(|a| a.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        }],
        ErrorDetail::InvalidRequest { field: Some(field) } => vec![format!("field: {field}")],
        _ => Vec::new(),
    }
}

/// The wire spelling of a serde enum value, for example `agent_error`.
pub fn wire<T: Serialize>(value: &T) -> String {
    match serde_json::to_value(value) {
        Ok(Value::String(text)) => text,
        Ok(other) => other.to_string(),
        Err(_) => "?".to_owned(),
    }
}

fn opt<T: Serialize>(value: Option<&T>) -> String {
    value.map(wire).unwrap_or_else(|| "-".to_owned())
}

/// One line per job: id, state or outcome, verdict, agent, node, title.
pub fn job_line(job: &JobView) -> String {
    let state = match &job.outcome {
        Some(outcome) => wire(outcome),
        None if job.question.is_some() => format!("{} (asks)", wire(&job.state)),
        None if job.quiet_since.is_some() => format!("{} (quiet)", wire(&job.state)),
        None => wire(&job.state),
    };
    format!(
        "{:<6} {:<16} {:<8} {:<14} {:<10} {}",
        job.id.to_string(),
        state,
        opt(job.verdict.as_ref()),
        job.agent.as_str(),
        job.node.as_ref().map(|n| n.as_str()).unwrap_or("-"),
        job.title
    )
}

/// The header of [`job_line`] tables.
pub const JOB_HEADER: &str = "JOB    STATE            VERDICT  AGENT          NODE       TITLE";

/// A job in detail.
pub fn job_detail(job: &JobView) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "{} {}", job.id, job.title);
    let _ = writeln!(out, "  task:      {}", job.task);
    let _ = writeln!(
        out,
        "  agent:     {} ({}{})",
        job.agent,
        job.runtime,
        job.model
            .as_deref()
            .map(|m| format!(", {m}"))
            .unwrap_or_default()
    );
    let _ = writeln!(
        out,
        "  node:      {}",
        job.node.as_ref().map(|n| n.as_str()).unwrap_or("-")
    );
    if let Some(target) = &job.target_node
        && job.node.as_ref() != Some(target)
    {
        let _ = writeln!(out, "  only on:   {target}");
    }
    if let Some(directory) = &job.working_directory {
        let _ = writeln!(out, "  directory: {directory}");
    }
    if let Some(commit) = &job.commit {
        let _ = writeln!(out, "  commit:    {commit}");
    }
    if let Some(changes) = &job.local {
        let _ = writeln!(out, "  code:      {}", local_code(changes));
        for file in &changes.changed_files {
            let _ = writeln!(out, "    {file}");
        }
    }
    if !job.files.is_empty() {
        let _ = writeln!(out, "  files:     {}", file_names(&job.files));
    }
    let _ = writeln!(out, "  state:     {}", wire(&job.state));
    let _ = writeln!(out, "  outcome:   {}", opt(job.outcome.as_ref()));
    if let Some(node_outcome) = &job.node_outcome {
        let _ = writeln!(out, "  node says: {}", wire(node_outcome));
    }
    let _ = writeln!(out, "  verdict:   {}", opt(job.verdict.as_ref()));
    if let Some(checks) = &job.checks {
        let _ = writeln!(
            out,
            "  checks:    {} of {} passed, {} reported (qarig report {})",
            checks.passed,
            checks.total,
            checks.reported,
            job.id.get()
        );
    }
    let _ = writeln!(out, "  attempts:  {}", job.attempts);
    let _ = writeln!(out, "  queued:    {} (hub clock)", job.queued_at);
    if let Some(at) = &job.started_at {
        let _ = writeln!(out, "  started:   {at} (node clock)");
    }
    if let Some(at) = &job.finished_at {
        let _ = writeln!(out, "  finished:  {at} (hub clock)");
    }
    if let Some(ms) = job.duration_ms {
        let _ = writeln!(out, "  duration:  {:.1} s", ms as f64 / 1000.0);
    }
    if let Some(earlier) = &job.continues {
        let how = if earlier.new_session {
            " (in a new session)"
        } else {
            ""
        };
        let _ = writeln!(out, "  continues: {}{how}", earlier.job);
    }
    if let Some(question) = &job.question {
        out.push_str(&question_text(question));
    }
    if let Some(at) = &job.quiet_since {
        let _ = writeln!(out, "  quiet since {at} (hub clock)");
    }
    if let Some(tokens) = &job.tokens {
        let _ = writeln!(out, "  tokens:    {}", tokens.total());
    }
    if let Some(waiting) = &job.waiting_for {
        let node = waiting
            .node
            .as_ref()
            .map(|node| format!(" ({node})"))
            .unwrap_or_default();
        let until = waiting
            .resets_at
            .map(|at| format!(", resets {at}"))
            .unwrap_or_default();
        let _ = writeln!(out, "  waiting:   {}{node}{until}", wire(&waiting.reason));
    }
    if let Some(rejection) = &job.last_rejection {
        let _ = writeln!(
            out,
            "  rejected:  by {} ({}{})",
            rejection.node,
            wire(&rejection.reason),
            rejection
                .detail
                .as_deref()
                .map(|d| format!(": {d}"))
                .unwrap_or_default()
        );
    }
    if let Some(stop) = &job.stop {
        let _ = writeln!(out, "  stop:      requested by {}", stop.requested_by);
    }
    let untrusted = &job.untrusted;
    let texts = [
        ("now doing", untrusted.now_doing.as_deref()),
        ("verdict summary", untrusted.verdict_summary.as_deref()),
        ("error", untrusted.error.as_deref()),
        ("final message", untrusted.final_message.as_deref()),
    ];
    for (label, text) in texts {
        if let Some(text) = text {
            let _ = writeln!(out, "  {label} (agent text, untrusted):");
            for line in text.lines() {
                let _ = writeln!(out, "    {line}");
            }
        }
    }
    if untrusted.final_message_truncated {
        let _ = writeln!(out, "    [cut; see `qarig logs {}`]", job.id.get());
    }
    out
}

/// A question an agent waits with, in text of its own.
fn question_text(question: &QuestionView) -> String {
    let mut out = format!(
        "  the agent asks (question {}, until {}; untrusted):\n",
        question.question, question.expires_at
    );
    for line in question.untrusted_text.lines() {
        let _ = writeln!(out, "    {line}");
    }
    if let Some(tried) = &question.untrusted_tried {
        out.push_str("  it tried:\n");
        for line in tried.lines() {
            let _ = writeln!(out, "    {line}");
        }
    }
    out
}

/// Why a job needs whoever waits for it.
pub fn attention_line(item: &AttentionView) -> String {
    match (item.kind, &item.question) {
        (AttentionKind::Question, Some(question)) => format!(
            "{} waits for an answer: qarig answer {} \"...\"\n{}",
            item.job,
            item.job.get(),
            question_text(question).trim_end()
        ),
        (AttentionKind::PersonNeeded, _) => {
            let waiting = item.waiting_for.as_ref();
            let machine = waiting
                .and_then(|w| w.node.as_ref())
                .map_or("a machine", |node| node.as_str());
            let what = match waiting.map(|w| w.reason) {
                Some(WaitReason::LoggedOut) => {
                    format!("the agent is not logged in on {machine}: log in there")
                }
                _ => format!("the screen of {machine} is locked: unlock it"),
            };
            format!("{} waits: {what}, and it starts by itself", item.job)
        }
        (AttentionKind::Offline, _) => {
            format!(
                "{} runs on a machine that went away at {}",
                item.job, item.at
            )
        }
        _ => format!(
            "{} has been quiet for long: see qarig logs {}",
            item.job,
            item.job.get()
        ),
    }
}

/// How code of the dispatching machine differs from what was pushed, in a line.
pub fn local_code(changes: &LocalChanges) -> String {
    let base = changes.base.get(..10).unwrap_or(&changes.base);
    let branch = changes
        .branch
        .as_deref()
        .map(|branch| format!(" ({branch})"))
        .unwrap_or_default();
    let mut text = format!("local, at {base}{branch}");
    for (count, one, many) in [
        (
            changes.unpushed_commits,
            "commit not pushed",
            "commits not pushed",
        ),
        (
            changes.changed_count,
            "file not committed",
            "files not committed",
        ),
    ] {
        if count > 0 {
            let what = if count == 1 { one } else { many };
            let _ = write!(text, ", {count} {what}");
        }
    }
    text
}

fn file_names(files: &[JobFile]) -> String {
    let names: Vec<&str> = files.iter().map(|file| file.name.as_str()).collect();
    names.join(", ")
}

/// What was sent along with a job, for whoever dispatched it.
pub fn sent_along(local: Option<&LocalCode>, files: &[JobFile]) -> String {
    let mut out = String::new();
    if let Some(local) = local {
        let _ = writeln!(out, "  code: {}", local_code(&local.changes));
    }
    if !files.is_empty() {
        let _ = writeln!(out, "  files: {}", file_names(files));
    }
    out
}

/// The text of a dispatch result.
pub fn dispatch_line(response: &DispatchResponse) -> String {
    let dedup = if response.deduplicated {
        " (deduplicated: an earlier dispatch with this key)"
    } else {
        ""
    };
    format!(
        "{} {} in task {}{dedup}",
        response.job,
        wire(&response.state),
        response.task
    )
}

/// The text of a stop or cancel result.
pub fn action_line(response: &JobActionResponse) -> String {
    let changed = if response.changed {
        ""
    } else {
        " (nothing to do)"
    };
    format!("{}{changed}", job_line(&response.job))
}

/// Agent definitions.
pub fn agents_table(agents: &[AgentView]) -> String {
    let mut out = String::from("AGENT            RUNTIME       MODEL            PERMISSIONS\n");
    for agent in agents {
        let _ = writeln!(
            out,
            "{:<16} {:<13} {:<16} {}",
            agent.name.as_str(),
            agent.runtime.to_string(),
            agent.model.as_deref().unwrap_or("(newest)"),
            wire(&agent.permissions)
        );
    }
    out
}

/// Nodes.
pub fn nodes_table(nodes: &[NodeView]) -> String {
    let mut out = String::from("NODE         ONLINE  RUNNING  RUNTIMES\n");
    for node in nodes {
        let runtimes: Vec<String> = node
            .runtimes
            .iter()
            .map(|r| {
                let version = r.version.as_deref().unwrap_or("?");
                if r.installed {
                    format!("{} {version}", r.runtime)
                } else {
                    format!("{} (not installed)", r.runtime)
                }
            })
            .collect();
        let _ = writeln!(
            out,
            "{:<12} {:<7} {:>3}/{:<4} {}{}",
            node.name.as_str(),
            if node.online { "yes" } else { "no" },
            node.running,
            node.max_parallel,
            runtimes.join(", "),
            node_notes(node)
        );
    }
    out
}

/// What is wrong with a node's tunnel, and why it gets no new jobs, or only the last ones:
/// draining, its quota used up.
fn node_notes(node: &NodeView) -> String {
    let mut notes = Vec::new();
    if let Some(tunnel) = &node.tunnel {
        let error = tunnel
            .last_error
            .as_ref()
            .map(|e| format!(": {e}"))
            .unwrap_or_default();
        match tunnel.state {
            TunnelState::Up if node.online => {}
            TunnelState::Up => {
                notes.push("tunnel up, but its node program is not connected".to_owned());
            }
            _ => notes.push(format!("tunnel {}{error}", wire(&tunnel.state))),
        }
    }
    if node.draining {
        notes.push("draining".to_owned());
    }
    for quota in &node.quota {
        let state = match quota.state {
            QuotaState::Exhausted => "quota used up",
            QuotaState::CreditsOnly => "quota used up, runs on credits",
            _ => continue,
        };
        let until = quota
            .resets_at
            .map(|at| format!(", resets {at}"))
            .unwrap_or_default();
        notes.push(format!("{}: {state}{until}", quota.runtime));
    }
    if notes.is_empty() {
        String::new()
    } else {
        format!(" [{}]", notes.join("; "))
    }
}

/// A task header line.
pub fn task_line(task: &TaskView) -> String {
    match &task.title {
        Some(title) => format!("task {} - {title}", task.id),
        None => format!("task {}", task.id),
    }
}

/// One step: sequence number, kind and its text (agent text, untrusted).
pub fn step_text(step: &StepView) -> String {
    let kind = step.untrusted.kind().as_str();
    let body = match &step.untrusted {
        StepPayload::Thinking { text } => text.clone(),
        StepPayload::Message { markdown } => markdown.clone(),
        StepPayload::ToolCall { title, status, .. } => format!("{title} [{}]", wire(status)),
        StepPayload::ToolResult {
            status,
            output,
            exit_code,
            ..
        } => {
            let code = exit_code.map(|c| format!(" exit {c}")).unwrap_or_default();
            format!("[{}{code}] {output}", wire(status))
        }
        StepPayload::FileChange { path, change, .. } => format!("{} {path}", wire(change)),
        StepPayload::Plan { entries } => entries
            .iter()
            .map(|e| format!("[{}] {}", wire(&e.status), e.content))
            .collect::<Vec<_>>()
            .join("\n"),
        StepPayload::Usage { tokens, model } => format!(
            "{} tokens{}",
            tokens.total(),
            model
                .as_deref()
                .map(|m| format!(" ({m})"))
                .unwrap_or_default()
        ),
        StepPayload::Error { message, code } => match code {
            Some(code) => format!("{code}: {message}"),
            None => message.clone(),
        },
        StepPayload::Lifecycle { event, text } => match text {
            Some(text) => format!("{event}: {text}"),
            None => event.clone(),
        },
        _ => String::new(),
    };
    let cut = if step.truncated { " [cut]" } else { "" };
    let mut out = format!("[{}] {kind}{cut}", step.seq);
    for line in body.lines() {
        let _ = write!(out, "\n    {line}");
    }
    out
}
