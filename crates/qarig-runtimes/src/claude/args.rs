//! The launch plan of a Claude Code job: the `claude -p` command line, the job's files
//! and the settings `start` needs (plan in architecture §4 and ADR 0023; every flag is in
//! the CLI reference, checked 2026-12-23, see `docs/validation.md`).
//!
//! ```text
//! claude -p --input-format stream-json --output-format stream-json --verbose
//!        --session-id <uuid>
//!        [--model <model>] [--effort <effort>]
//!        [--append-system-prompt-file <job>/config/instructions.md]
//!        --mcp-config <job>/config/mcp.json --strict-mcp-config
//!        [--plugin-dir <job>/plugin]
//!        [--json-schema '<verdict schema>']
//!        [--setting-sources user]
//!        --permission-mode <mode> [--tools <built-in tools>] [--allowedTools mcp__<server>__*,...]
//!        --settings <job>/config/settings.json
//! ```
//!
//! - The prompt is never on the command line: variadic flags (`--mcp-config`,
//!   `--allowedTools`) swallow a trailing positional prompt (spike S5); it goes to stdin as
//!   a stream-json user message.
//! - `--mcp-config` with `--strict-mcp-config` is always passed, an empty table when the
//!   job has no MCP servers, so the user's, the project's and plugins' MCP servers are not
//!   loaded. A secret in a server's `env` or `headers` is written as a `${QARIG_MCP_<SERVER>_<VAR>}`
//!   reference, which Claude Code expands from its environment; the value goes into
//!   [`LaunchPlan::mcp_env`], so it never reaches a file or an argument. Any other value
//!   holding `$` is passed the same way, as literal text, so that Claude Code's expansion
//!   never reads the node's environment; `${` in `command`, `args` or `url` is refused
//!   ([`mcp_config`]).
//! - Permissions follow ADR 0023's table: a permission mode, an allow-list of built-in
//!   tools (tools a later version adds stay unavailable), and for `workspace-write` on
//!   macOS and Linux Claude Code's sandbox in the per-job settings file. Native Windows has
//!   no sandbox, so `workspace-write` gets no shell tool there. The job's own MCP servers
//!   are pre-approved with `--allowedTools mcp__<server>__*`.
//! - `read-only` and `workspace-write` jobs load no settings of the repository
//!   (`--setting-sources user`, which the permissions page recommends for repositories one
//!   does not trust; ADR 0030): `claude -p` would run its hooks, `apiKeyHelper` and plugins
//!   outside the sandbox and whatever the permission mode, and a job tests whatever commit it
//!   is given. The repository's `CLAUDE.md` is not loaded then either; the agent is told to read it.
//! - The per-job settings file (`--settings`, which ranks above the user's, the project's
//!   and local settings and below managed settings) sets `DISABLE_AUTOUPDATER`,
//!   `DISABLE_ERROR_REPORTING` and the job's telemetry variables in its `env`, because a
//!   settings file's `env` replaces variables inherited from the process; the same
//!   variables are set in the process environment too, where inherited `OTEL_*` variables
//!   are removed first. The telemetry variables include every signal's own endpoint,
//!   protocol and headers ([`TELEMETRY_ENV_NAMES`]), since settings merge `env` by key and
//!   a per-signal variable wins over the generic one.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use qarig_platform::ATTEMPT_MARKER_ENV_VAR;
use qarig_protocol::domain::{
    Permissions, RuntimeId, SnapshotMcpServer, VerdictMode, node_secret_refs,
};
use qarig_protocol::ids::{AttemptNo, JobId, LeaseEpoch};
use qarig_protocol::usage::TokenCounts;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::RuntimeError;
use crate::info::BillingMode;
use crate::job::{JOB_ENV_VAR, JobDir, JobSpec, TelemetryEndpoint};
use crate::plan::{EnvValue, LaunchPlan, PlannedCopy, PlannedFile};

/// The namespace of the session ids qarig chooses (UUID v5 of
/// `<node instance>/<lease epoch>`). Fixed forever: the same attempt always gets the same
/// session id, also after a node restart.
pub(crate) const SESSION_NAMESPACE: Uuid =
    Uuid::from_u128(0xac52_2a70_6e09_4f49_990f_9e07_2dba_7d60);

/// The model of a definition that names none: Claude Code's alias for the newest Sonnet.
pub(crate) const AUTOMATIC_MODEL: &str = "sonnet";

/// The `--effort` values the CLI reference lists. Others are refused, not approximated.
pub(crate) const EFFORTS: [&str; 6] = ["low", "medium", "high", "xhigh", "max", "ultracode"];

/// The name of the plugin that carries a job's skills; Claude Code names them
/// `qarig-job:<skill>` (spike S5).
pub(crate) const PLUGIN_NAME: &str = "qarig-job";

/// The job directory's plugin directory, relative to it.
pub(crate) const PLUGIN_DIR: &str = "plugin";
/// The MCP configuration, relative to the job directory.
pub(crate) const MCP_CONFIG_FILE: &str = "config/mcp.json";
/// The per-job settings file, relative to the job directory.
pub(crate) const SETTINGS_FILE: &str = "config/settings.json";
/// The instructions, relative to the job directory.
pub(crate) const INSTRUCTIONS_FILE: &str = "config/instructions.md";
/// What a job is told whose repository's settings, and with them its `CLAUDE.md`, are not
/// loaded.
pub(crate) const READ_PROJECT_INSTRUCTIONS: &str = "The project's own instructions were not loaded. Before you start, read those the working \
     directory has: `CLAUDE.md`, `.claude/CLAUDE.md` and the files in `.claude/rules/`.";

/// The file a skill directory's entry point has.
pub(crate) const SKILL_FILE_NAME: &str = "SKILL.md";

/// Built-in tools for reading and searching (tools reference, checked 2026-12-23).
const READ_TOOLS: [&str; 3] = ["Read", "Glob", "Grep"];
/// Built-in planning tools.
const PLAN_TOOLS: [&str; 5] = [
    "TodoWrite",
    "TaskCreate",
    "TaskGet",
    "TaskList",
    "TaskUpdate",
];
/// Subagents and stopping them.
const AGENT_TOOLS: [&str; 2] = ["Agent", "TaskStop"];
/// Skills, loading deferred tools (MCP tools may be deferred), and the job's MCP
/// servers' resources.
const SUPPORT_TOOLS: [&str; 4] = [
    "Skill",
    "ToolSearch",
    "ListMcpResourcesTool",
    "ReadMcpResourceTool",
];
/// File-editing tools.
const EDIT_TOOLS: [&str; 3] = ["Edit", "Write", "NotebookEdit"];
/// The shell tool given with Claude Code's sandbox (macOS and Linux only).
const SHELL_TOOLS: [&str; 1] = ["Bash"];

/// Environment variables every job sets, in its settings file and its process: no update
/// during a job (the version and the fingerprint must not change under it), no error
/// reports. `DISABLE_TELEMETRY` is left alone: it also turns off feature flags (ADR 0023).
pub(crate) const JOB_SETTINGS_ENV: [(&str, &str); 2] = [
    ("DISABLE_AUTOUPDATER", "1"),
    ("DISABLE_ERROR_REPORTING", "1"),
];

/// Inherited variables removed from a job's environment besides `OTEL_*`: those Claude
/// Code sets for the processes it starts. A node started from a Claude Code session would
/// otherwise make the job's Claude Code look like it runs inside that session.
pub(crate) const REMOVED_ENV: [&str; 2] = ["CLAUDECODE", "CLAUDE_CODE_SESSION_ID"];

/// Where the job's agent runs, as far as Claude Code's permissions differ.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Host {
    /// Native Windows: no sandbox.
    Windows,
    /// macOS, Linux, WSL2: Claude Code's sandbox is available.
    Unix,
}

impl Host {
    /// The host this build runs on.
    pub(crate) fn current() -> Self {
        if cfg!(windows) {
            Self::Windows
        } else {
            Self::Unix
        }
    }
}

/// What `start` needs beyond the command line, stored in [`LaunchPlan::session`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SessionPlan {
    /// The job.
    pub job: JobId,
    /// The attempt.
    pub attempt: AttemptNo,
    /// The attempt's lease epoch.
    pub lease_epoch: LeaseEpoch,
    /// The attempt's job directory.
    pub job_dir: PathBuf,
    /// The working directory.
    pub cwd: PathBuf,
    /// The session id passed with `--session-id`; for a copy of an earlier session, that one's
    /// id: Claude Code gives the copy an id of its own and says it.
    pub session_id: String,
    /// Whether the session is a copy (`--resume` with `--fork-session`).
    #[serde(default)]
    pub fork: bool,
    /// The tokens the earlier session had used.
    #[serde(default)]
    pub fork_usage: Option<TokenCounts>,
    /// The version `prepare` found, if any.
    #[serde(default)]
    pub version: Option<String>,
    /// The model asked for, if any.
    #[serde(default)]
    pub model: Option<String>,
    /// The permission mode asked for; `system/init` must report it.
    pub permission_mode: String,
    /// The job's MCP servers: the only ones that may be active.
    #[serde(default)]
    pub mcp_servers: Vec<String>,
    /// Whether a structured verdict was asked for (`--json-schema`).
    #[serde(default)]
    pub verdict: bool,
    /// How the account is billed, as `prepare` detected it (`billingMode` on the wire:
    /// `subscription` or `api`), if known.
    #[serde(default)]
    pub billing: Option<String>,
}

impl SessionPlan {
    /// Reads the settings back from a plan.
    pub(crate) fn from_plan(plan: &LaunchPlan) -> Result<Self, RuntimeError> {
        serde_json::from_value(plan.session.clone())
            .map_err(|e| RuntimeError::InvalidPlan(format!("not a Claude Code launch plan: {e}")))
    }

    /// The billing mode `prepare` detected, if known.
    pub(crate) fn billing_mode(&self) -> Option<BillingMode> {
        match self.billing.as_deref() {
            Some("subscription") => Some(BillingMode::Subscription),
            Some("api") => Some(BillingMode::Api),
            _ => None,
        }
    }
}

/// The permission mode of a permission level (ADR 0023).
pub(crate) fn permission_mode(permissions: Permissions) -> &'static str {
    match permissions {
        Permissions::ReadOnly => "dontAsk",
        Permissions::WorkspaceWrite => "acceptEdits",
        Permissions::FullAccess => "bypassPermissions",
    }
}

/// The built-in tools of a permission level on `host` (ADR 0023): reading, searching,
/// planning, subagents and skills in every level; file edits from `workspace-write`; Bash
/// only with the sandbox (`workspace-write` on macOS and Linux); no network tools below
/// `full-access`, which gets Claude Code's default set (`None`, no `--tools`).
pub(crate) fn tools(permissions: Permissions, host: Host) -> Option<Vec<&'static str>> {
    let mut list: Vec<&str> = READ_TOOLS
        .iter()
        .chain(&PLAN_TOOLS)
        .chain(&AGENT_TOOLS)
        .chain(&SUPPORT_TOOLS)
        .copied()
        .collect();
    match permissions {
        Permissions::ReadOnly => {}
        Permissions::WorkspaceWrite => {
            list.extend(EDIT_TOOLS);
            if host == Host::Unix {
                list.extend(SHELL_TOOLS);
            }
        }
        Permissions::FullAccess => return None,
    }
    Some(list)
}

/// The session id of an attempt: UUID v5 of `<node instance>/<lease epoch>` under
/// [`SESSION_NAMESPACE`]. The node instance is read from the attempt marker, which the
/// node builds as `<instance>-<lease epoch>` ([`qarig_platform::AttemptMarker::new`]);
/// a marker of another form is used whole.
pub(crate) fn session_id(job: &JobSpec) -> Uuid {
    let epoch = job.lease_epoch.get();
    let marker = job.marker.value();
    let instance = marker.strip_suffix(&format!("-{epoch}")).unwrap_or(marker);
    Uuid::new_v5(&SESSION_NAMESPACE, format!("{instance}/{epoch}").as_bytes())
}

/// What `prepare` found about the installation that runs a job.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Found<'a> {
    /// The program.
    pub program: &'a Path,
    /// Its version, if known.
    pub version: Option<&'a str>,
    /// How its account is billed.
    pub billing: BillingMode,
}

/// Builds the launch plan for `job` from what `prepare` found: the installation, the
/// configuration directory when qarig sets one, the host, and the names of the
/// `OTEL_*` variables the node's environment holds. Pure: touches no files.
pub(crate) fn build_plan(
    job: &JobSpec,
    dir: &JobDir,
    found: Found<'_>,
    config_dir: Option<&Path>,
    host: Host,
    inherited_otel: &[String],
) -> Result<LaunchPlan, RuntimeError> {
    let Found {
        program,
        version,
        billing,
    } = found;
    let definition = job.definition();
    if definition.runtime != RuntimeId::ClaudeCode {
        return Err(RuntimeError::InvalidPlan(format!(
            "the Claude Code runtime cannot run a `{}` definition",
            definition.runtime
        )));
    }
    // Claude Code and its tools get plain paths, as Codex does.
    let cwd = qarig_platform::paths::plain(&job.working_dir);
    let at = |relative: &str| {
        qarig_platform::paths::plain(&dir.path().join(relative))
            .to_string_lossy()
            .into_owned()
    };
    let session_id = match &job.fork {
        Some(fork) => fork.session.session_id.to_string(),
        None => session_id(job).to_string(),
    };
    let mode = permission_mode(definition.permissions);

    let mut args: Vec<String> = [
        "-p",
        "--input-format",
        "stream-json",
        "--output-format",
        "stream-json",
        "--verbose",
    ]
    .into_iter()
    .map(str::to_owned)
    .collect();
    if job.fork.is_some() {
        args.extend([
            "--resume".to_owned(),
            session_id.clone(),
            "--fork-session".to_owned(),
        ]);
    } else {
        args.extend(["--session-id".to_owned(), session_id.clone()]);
    }
    let model = definition.model.as_deref().unwrap_or(AUTOMATIC_MODEL);
    args.extend(["--model".to_owned(), model.to_owned()]);
    if let Some(effort) = &definition.effort {
        if !EFFORTS.contains(&effort.as_str()) {
            return Err(unsupported(
                "effort",
                format!(
                    "Claude Code accepts the efforts {}; `{effort}` is not one of them",
                    EFFORTS.join(", ")
                ),
            ));
        }
        args.extend(["--effort".to_owned(), effort.as_str().to_owned()]);
    }
    let mut files = Vec::new();
    let confined = definition.permissions != Permissions::FullAccess;
    let instructions: Vec<&str> = definition
        .instructions
        .as_deref()
        .into_iter()
        .chain(confined.then_some(READ_PROJECT_INSTRUCTIONS))
        .collect();
    if !instructions.is_empty() {
        files.push(PlannedFile {
            path: PathBuf::from(INSTRUCTIONS_FILE),
            contents: instructions.join("\n\n"),
            private: false,
        });
        args.extend([
            "--append-system-prompt-file".to_owned(),
            at(INSTRUCTIONS_FILE),
        ]);
    }

    let (mcp, mcp_env) = mcp_config(&definition.mcp)?;
    files.push(PlannedFile {
        path: PathBuf::from(MCP_CONFIG_FILE),
        contents: pretty(&mcp)?,
        private: false,
    });
    args.extend([
        "--mcp-config".to_owned(),
        at(MCP_CONFIG_FILE),
        "--strict-mcp-config".to_owned(),
    ]);

    let mut copies = Vec::new();
    if !definition.skills.is_empty() {
        files.push(PlannedFile {
            path: Path::new(PLUGIN_DIR)
                .join(".claude-plugin")
                .join("plugin.json"),
            contents: pretty(&json!({
                "name": PLUGIN_NAME,
                "description": "The skills of a qarig job",
            }))?,
            private: false,
        });
        for skill in &definition.skills {
            if dir.skill_dir(&skill.name).is_none() {
                return Err(RuntimeError::InvalidPlan(format!(
                    "`{}` is not a valid skill name",
                    skill.name
                )));
            }
            copies.push(PlannedCopy {
                from: Path::new("skills").join(&skill.name),
                to: Path::new(PLUGIN_DIR).join("skills").join(&skill.name),
            });
        }
        args.extend(["--plugin-dir".to_owned(), at(PLUGIN_DIR)]);
    }

    let verdict = definition.verdict == VerdictMode::Structured;
    if verdict {
        let schema = serde_json::to_string(&crate::io::verdict_schema()).map_err(|e| {
            RuntimeError::InvalidPlan(format!("cannot encode the verdict schema: {e}"))
        })?;
        args.extend(["--json-schema".to_owned(), schema]);
    }
    if confined {
        args.extend(["--setting-sources".to_owned(), "user".to_owned()]);
    }
    args.extend(["--permission-mode".to_owned(), mode.to_owned()]);
    if let Some(tools) = tools(definition.permissions, host) {
        args.extend(["--tools".to_owned(), tools.join(",")]);
    }
    if !definition.mcp.is_empty() {
        let allowed: Vec<String> = definition
            .mcp
            .keys()
            .map(|name| format!("mcp__{name}__*"))
            .collect();
        args.extend(["--allowedTools".to_owned(), allowed.join(",")]);
    }

    // The same variables in the settings file and in the process.
    let mut job_env: Vec<(String, String)> = JOB_SETTINGS_ENV
        .iter()
        .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
        .collect();
    if let Some(telemetry) = &job.telemetry {
        job_env.extend(telemetry_env(telemetry));
    }
    let mut settings = json!({
        "env": job_env.iter().map(|(k, v)| (k.clone(), Value::String(v.clone()))).collect::<Map<_, _>>(),
    });
    if definition.permissions == Permissions::WorkspaceWrite && host == Host::Unix {
        // No network domains are added; `failIfUnavailable` makes Claude Code stop at
        // start instead of running Bash unsandboxed when the sandbox cannot run.
        settings["sandbox"] = json!({
            "enabled": true,
            "autoAllowBashIfSandboxed": true,
            "allowUnsandboxedCommands": false,
            "failIfUnavailable": true,
        });
    }
    files.push(PlannedFile {
        path: PathBuf::from(SETTINGS_FILE),
        contents: pretty(&settings)?,
        private: false,
    });
    args.extend(["--settings".to_owned(), at(SETTINGS_FILE)]);

    let mut env: BTreeMap<String, EnvValue> = job.base_env().into_iter().collect();
    for (name, value) in job_env {
        env.insert(name, EnvValue::Literal(value));
    }
    if let Some(dir) = config_dir {
        env.insert(
            super::CLAUDE_CONFIG_DIR_ENV_VAR.to_owned(),
            EnvValue::Literal(dir.to_string_lossy().into_owned()),
        );
    }
    let mut env_remove: Vec<String> = inherited_otel
        .iter()
        .filter(|name| crate::plan::is_otel_var(name))
        .cloned()
        .chain(REMOVED_ENV.iter().map(|name| (*name).to_owned()))
        .collect();
    env_remove.sort();
    env_remove.dedup();

    let session = SessionPlan {
        job: job.job,
        attempt: job.attempt,
        lease_epoch: job.lease_epoch,
        job_dir: dir.path().to_path_buf(),
        cwd: cwd.clone(),
        session_id,
        fork: job.fork.is_some(),
        fork_usage: job.fork.as_ref().and_then(|f| f.usage),
        version: version.map(str::to_owned),
        model: Some(model.to_owned()),
        permission_mode: mode.to_owned(),
        mcp_servers: definition.mcp.keys().cloned().collect(),
        verdict,
        billing: billing.as_wire().map(str::to_owned),
    };
    let plan = LaunchPlan {
        runtime: RuntimeId::ClaudeCode,
        program: program.to_path_buf(),
        args,
        env,
        mcp_env,
        env_remove,
        cwd,
        files,
        copies,
        session: serde_json::to_value(&session).map_err(|e| {
            RuntimeError::InvalidPlan(format!("cannot encode the session settings: {e}"))
        })?,
    };
    plan.validate()?;
    Ok(plan)
}

/// The OpenTelemetry variables a job with a telemetry endpoint sets, in its settings file
/// and its process ([`telemetry_env`]). Settings merge `env` by key, and the OpenTelemetry
/// exporters prefer a signal's own endpoint, protocol and headers to the generic ones, so
/// every one of them is set: a per-signal variable in the user's settings would otherwise
/// send the job's telemetry elsewhere (Claude Code ignores these variables in project and
/// local settings, but older versions may not). Only managed settings rank above the
/// job's.
pub(crate) const TELEMETRY_ENV_NAMES: [&str; 17] = [
    "CLAUDE_CODE_ENABLE_TELEMETRY",
    "OTEL_LOGS_EXPORTER",
    "OTEL_METRICS_EXPORTER",
    "OTEL_EXPORTER_OTLP_PROTOCOL",
    "OTEL_EXPORTER_OTLP_LOGS_PROTOCOL",
    "OTEL_EXPORTER_OTLP_METRICS_PROTOCOL",
    "OTEL_EXPORTER_OTLP_TRACES_PROTOCOL",
    "OTEL_EXPORTER_OTLP_ENDPOINT",
    "OTEL_EXPORTER_OTLP_LOGS_ENDPOINT",
    "OTEL_EXPORTER_OTLP_METRICS_ENDPOINT",
    "OTEL_EXPORTER_OTLP_TRACES_ENDPOINT",
    "OTEL_EXPORTER_OTLP_HEADERS",
    "OTEL_EXPORTER_OTLP_LOGS_HEADERS",
    "OTEL_EXPORTER_OTLP_METRICS_HEADERS",
    "OTEL_EXPORTER_OTLP_TRACES_HEADERS",
    "OTEL_LOGS_EXPORT_INTERVAL",
    "OTEL_METRIC_EXPORT_INTERVAL",
];

/// The OpenTelemetry variables of a job's receiver (monitoring page, plan §3.3): logs and
/// metrics over OTLP/HTTP with protobuf to the job's own endpoint, every signal's own
/// endpoint (with its path, as per-signal endpoints are used as given) and protocol set to
/// the same, and no headers ([`TELEMETRY_ENV_NAMES`]); tagged with the endpoint's resource
/// attributes. Traces are not switched on, but if a settings file switches them on they go
/// to the job's endpoint too.
pub(crate) fn telemetry_env(telemetry: &TelemetryEndpoint) -> Vec<(String, String)> {
    let base = telemetry.base_url.trim_end_matches('/');
    let signal = |path: &str| format!("{base}/v1/{path}");
    let protocol = "http/protobuf".to_owned();
    let values: [String; 17] = [
        "1".to_owned(),
        "otlp".to_owned(),
        "otlp".to_owned(),
        protocol.clone(),
        protocol.clone(),
        protocol.clone(),
        protocol,
        base.to_owned(),
        signal("logs"),
        signal("metrics"),
        signal("traces"),
        String::new(),
        String::new(),
        String::new(),
        String::new(),
        "1000".to_owned(),
        "10000".to_owned(),
    ];
    let mut env: Vec<(String, String)> = TELEMETRY_ENV_NAMES
        .iter()
        .map(|name| (*name).to_owned())
        .zip(values)
        .collect();
    if !telemetry.resource_attributes.is_empty() {
        let attributes: Vec<String> = telemetry
            .resource_attributes
            .iter()
            .map(|(k, v)| format!("{}={}", percent_encode(k), percent_encode(v)))
            .collect();
        env.push(("OTEL_RESOURCE_ATTRIBUTES".to_owned(), attributes.join(",")));
    }
    env
}

/// Percent-encodes everything but unreserved URI characters, as `OTEL_RESOURCE_ATTRIBUTES`
/// expects for `,`, `=`, `%` and spaces.
fn percent_encode(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            out.push(char::from(byte));
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// The variables of the job's MCP servers, by server ([`LaunchPlan::mcp_env`]).
pub(crate) type McpEnv = BTreeMap<String, BTreeMap<String, EnvValue>>;

/// The `--mcp-config` file and the servers' variables: stdio servers with `command`,
/// `args` and `env`, HTTP servers with `url` and `headers` (MCP page).
///
/// Claude Code expands every `${VAR}` in these fields from its own environment, which is
/// the node's, so a value written as it is could send any of the node's variables to an
/// MCP server, secrets the node's policy does not list (`[policy] mcp_secrets`) and other
/// servers' variables included. Therefore:
///
/// - an `env` or `headers` value holding a `${node:NAME}` secret, or any `$` at all,
///   becomes a `${QARIG_MCP_<SERVER>_<VAR>}` reference whose value goes into `mcp_env`: the
///   template with its secrets still as references, or the literal text. Claude Code
///   expands the reference once, so the text it gets stays literal;
/// - `${` in `command`, `args` or `url` is refused ([`RuntimeError::UnsupportedOption`]):
///   there is no documented way to pass it literally;
/// - other values are written as they are.
///
/// stdio servers also get the job id and the attempt marker from Claude Code's environment
/// (references qarig writes itself).
pub(crate) fn mcp_config(
    servers: &BTreeMap<String, SnapshotMcpServer>,
) -> Result<(Value, McpEnv), RuntimeError> {
    let mut entries = Map::new();
    let mut mcp_env = BTreeMap::new();
    for (name, server) in servers {
        if !is_server_name(name) {
            return Err(unsupported(
                "mcp",
                format!(
                    "the MCP server name `{name}` must consist of letters, digits, `_` and `-`, \
                     without `__`, to name its tools `mcp__<server>__<tool>`"
                ),
            ));
        }
        for value in server.env.values().chain(server.headers.values()) {
            node_secret_refs(value).map_err(|e| RuntimeError::InvalidPlan(e.to_string()))?;
        }
        let expanded = server
            .command
            .iter()
            .map(|command| ("command", command))
            .chain(server.args.iter().map(|arg| ("args", arg)))
            .chain(server.url.iter().map(|url| ("url", url)))
            .find(|(_, text)| text.contains("${"));
        if let Some((field, _)) = expanded {
            return Err(unsupported(
                "mcp",
                format!(
                    "the `{field}` of MCP server `{name}` contains `${{`, which Claude Code would \
                     expand from the node's environment and which qarig cannot pass \
                     literally; remove it (a secret belongs in `env` or `headers` as \
                     `${{node:NAME}}`)"
                ),
            ));
        }
        let mut vars = BTreeMap::new();
        let mut clash: Option<String> = None;
        let mut values = |table: &BTreeMap<String, String>| -> Map<String, Value> {
            table
                .iter()
                .map(|(key, value)| {
                    let through_variable = match EnvValue::from_definition(value) {
                        template @ EnvValue::WithSecrets(_) => Some(template),
                        // Claude Code would expand it: passed through a variable, it stays
                        // literal.
                        literal if value.contains('$') => Some(literal),
                        _ => None,
                    };
                    let written = match through_variable {
                        Some(env_value) => {
                            let var = env_ref(name, key);
                            let reference = format!("${{{var}}}");
                            if vars.insert(var, env_value).is_some() {
                                clash = Some(key.clone());
                            }
                            reference
                        }
                        None => value.clone(),
                    };
                    (key.clone(), Value::String(written))
                })
                .collect()
        };
        let entry = match (&server.command, &server.url) {
            (Some(command), None) => {
                let mut env = values(&server.env);
                for var in [JOB_ENV_VAR, ATTEMPT_MARKER_ENV_VAR] {
                    env.entry(var.to_owned())
                        .or_insert_with(|| Value::String(format!("${{{var}}}")));
                }
                json!({ "type": "stdio", "command": command, "args": server.args, "env": env })
            }
            (None, Some(url)) => {
                json!({ "type": "http", "url": url, "headers": values(&server.headers) })
            }
            _ => {
                return Err(RuntimeError::InvalidPlan(format!(
                    "MCP server `{name}` must set exactly one of `command` or `url`"
                )));
            }
        };
        if let Some(key) = clash {
            return Err(unsupported(
                "mcp",
                format!(
                    "two keys of MCP server `{name}` differ only in case or punctuation (one is \
                     `{key}`), so their values would share one variable; rename one"
                ),
            ));
        }
        entries.insert(name.clone(), entry);
        mcp_env.insert(name.clone(), vars);
    }
    Ok((json!({ "mcpServers": entries }), mcp_env))
}

/// Whether `name` can be an MCP server name in tool names (`mcp__<server>__<tool>`).
pub(crate) fn is_server_name(name: &str) -> bool {
    !name.is_empty()
        && !name.contains("__")
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// The variable that carries `key` (an environment variable or header) of `server`:
/// `QARIG_MCP_<SERVER>_<KEY>`, upper case, other characters as `_`.
pub(crate) fn env_ref(server: &str, key: &str) -> String {
    let clean = |text: &str| -> String {
        text.chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() {
                    c.to_ascii_uppercase()
                } else {
                    '_'
                }
            })
            .collect()
    };
    format!("QARIG_MCP_{}_{}", clean(server), clean(key))
}

fn pretty(value: &Value) -> Result<String, RuntimeError> {
    serde_json::to_string_pretty(value)
        .map(|mut text| {
            text.push('\n');
            text
        })
        .map_err(|e| RuntimeError::InvalidPlan(format!("cannot encode a job file: {e}")))
}

fn unsupported(option: &str, detail: String) -> RuntimeError {
    RuntimeError::UnsupportedOption {
        runtime: RuntimeId::ClaudeCode,
        option: option.to_owned(),
        detail,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use qarig_platform::AttemptMarker;
    use qarig_protocol::Sha256Digest;
    use qarig_protocol::domain::{
        AgentDefSnapshot, Effort, ResolvedAgentDef, SkillRef, SnapshotRequirements,
    };
    use qarig_protocol::ids::{AgentName, TaskId};

    fn definition(permissions: Permissions) -> ResolvedAgentDef {
        ResolvedAgentDef {
            runtime: RuntimeId::ClaudeCode,
            model: None,
            effort: None,
            instructions: None,
            skills: vec![],
            mcp: BTreeMap::new(),
            permissions,
            requires: SnapshotRequirements::default(),
            verdict: VerdictMode::Off,
            user_plugins: false,
        }
    }

    fn job(definition: ResolvedAgentDef) -> JobSpec {
        JobSpec {
            job: JobId::new(12),
            task: TaskId::new("cli:1"),
            attempt: AttemptNo::FIRST,
            lease_epoch: LeaseEpoch::new(57),
            agent: AgentDefSnapshot::new(AgentName::new("claude-tester"), false, definition)
                .unwrap_or_else(|e| panic!("{e}")),
            prompt: "Check the login page.".into(),
            working_dir: PathBuf::from("/home/me/project"),
            telemetry: None,
            timeout: None,
            marker: AttemptMarker::new("0b5c-node", 57),
            fork: None,
        }
    }

    fn dir() -> JobDir {
        JobDir::new("/home/me/data/jobs/12-1-57")
    }

    fn build(definition: ResolvedAgentDef, host: Host) -> Result<LaunchPlan, RuntimeError> {
        build_plan(
            &job(definition),
            &dir(),
            Found {
                program: Path::new("/home/me/.local/bin/claude"),
                version: Some("2.1.357"),
                billing: BillingMode::Subscription,
            },
            None,
            host,
            &[],
        )
    }

    fn file<'a>(plan: &'a LaunchPlan, path: &str) -> &'a str {
        plan.files
            .iter()
            .find(|f| f.path == Path::new(path))
            .map(|f| f.contents.as_str())
            .unwrap_or_else(|| panic!("no file {path}"))
    }

    fn json_file(plan: &LaunchPlan, path: &str) -> Value {
        serde_json::from_str(file(plan, path)).unwrap_or_else(|e| panic!("{e}"))
    }

    fn at(relative: &str) -> String {
        qarig_platform::paths::plain(&dir().path().join(relative))
            .to_string_lossy()
            .into_owned()
    }

    const READ_ONLY_TOOLS: &str = "Read,Glob,Grep,TodoWrite,TaskCreate,TaskGet,TaskList,TaskUpdate,\
                                   Agent,TaskStop,Skill,ToolSearch,ListMcpResourcesTool,ReadMcpResourceTool";

    #[test]
    fn golden_args_of_a_read_only_job_without_mcp_servers() {
        let plan =
            build(definition(Permissions::ReadOnly), Host::Unix).unwrap_or_else(|e| panic!("{e}"));
        let session = SessionPlan::from_plan(&plan).unwrap_or_else(|e| panic!("{e}"));
        let expected: Vec<String> = [
            "-p",
            "--input-format",
            "stream-json",
            "--output-format",
            "stream-json",
            "--verbose",
            "--session-id",
            &session.session_id,
            "--model",
            "sonnet",
            "--append-system-prompt-file",
            &at(INSTRUCTIONS_FILE),
            "--mcp-config",
            &at(MCP_CONFIG_FILE),
            "--strict-mcp-config",
            "--setting-sources",
            "user",
            "--permission-mode",
            "dontAsk",
            "--tools",
            READ_ONLY_TOOLS,
            "--settings",
            &at(SETTINGS_FILE),
        ]
        .into_iter()
        .map(str::to_owned)
        .collect();
        assert_eq!(plan.args, expected);
        assert_eq!(
            json_file(&plan, MCP_CONFIG_FILE),
            json!({ "mcpServers": {} })
        );
        assert_eq!(
            json_file(&plan, SETTINGS_FILE),
            json!({ "env": { "DISABLE_AUTOUPDATER": "1", "DISABLE_ERROR_REPORTING": "1" } })
        );
        assert_eq!(
            plan.env["DISABLE_AUTOUPDATER"],
            EnvValue::Literal("1".into())
        );
        assert_eq!(plan.env[JOB_ENV_VAR], EnvValue::Literal("12".into()));
        assert_eq!(
            plan.env[ATTEMPT_MARKER_ENV_VAR],
            EnvValue::Literal("0b5c-node-57".into())
        );
        assert_eq!(
            plan.env_remove,
            vec!["CLAUDECODE", "CLAUDE_CODE_SESSION_ID"]
        );
        // Without an endpoint (`[node] telemetry = false`) qarig sets no telemetry
        // variable of its own: the user's Claude Code settings decide.
        assert!(
            plan.env
                .keys()
                .all(|k| !crate::plan::is_otel_var(k) && k != "CLAUDE_CODE_ENABLE_TELEMETRY"),
            "{:?}",
            plan.env
        );
        assert!(plan.copies.is_empty());
        assert_eq!(session.permission_mode, "dontAsk");
        assert!(!session.verdict);
        assert_eq!(session.version.as_deref(), Some("2.1.357"));
        assert_eq!(session.billing_mode(), Some(BillingMode::Subscription));
        // No network and no shell tool, no edits.
        for tool in [
            "WebFetch",
            "WebSearch",
            "Bash",
            "PowerShell",
            "Edit",
            "Write",
        ] {
            assert!(!READ_ONLY_TOOLS.split(',').any(|t| t == tool), "{tool}");
        }
    }

    #[test]
    fn permissions_follow_the_table_on_each_host() {
        let tools_of = |permissions, host| {
            let plan = build(definition(permissions), host).unwrap_or_else(|e| panic!("{e}"));
            let mode = plan
                .args
                .iter()
                .position(|a| a == "--permission-mode")
                .map(|i| plan.args[i + 1].clone());
            let tools = plan
                .args
                .iter()
                .position(|a| a == "--tools")
                .map(|i| plan.args[i + 1].clone());
            (mode, tools, json_file(&plan, SETTINGS_FILE))
        };
        for host in [Host::Unix, Host::Windows] {
            let (mode, tools, settings) = tools_of(Permissions::ReadOnly, host);
            assert_eq!(mode.as_deref(), Some("dontAsk"));
            assert_eq!(tools.as_deref(), Some(READ_ONLY_TOOLS));
            assert!(settings.get("sandbox").is_none());

            let (mode, tools, _) = tools_of(Permissions::FullAccess, host);
            assert_eq!(mode.as_deref(), Some("bypassPermissions"));
            assert_eq!(tools, None, "full-access gets the default set");
        }

        let (mode, tools, settings) = tools_of(Permissions::WorkspaceWrite, Host::Unix);
        assert_eq!(mode.as_deref(), Some("acceptEdits"));
        assert_eq!(
            tools.as_deref(),
            Some(format!("{READ_ONLY_TOOLS},Edit,Write,NotebookEdit,Bash").as_str())
        );
        assert_eq!(
            settings["sandbox"],
            json!({
                "enabled": true,
                "autoAllowBashIfSandboxed": true,
                "allowUnsandboxedCommands": false,
                "failIfUnavailable": true
            })
        );

        // Native Windows has no sandbox: edits, but no shell tool.
        let (mode, tools, settings) = tools_of(Permissions::WorkspaceWrite, Host::Windows);
        assert_eq!(mode.as_deref(), Some("acceptEdits"));
        assert_eq!(
            tools.as_deref(),
            Some(format!("{READ_ONLY_TOOLS},Edit,Write,NotebookEdit").as_str())
        );
        assert!(settings.get("sandbox").is_none());
    }

    #[test]
    fn model_effort_instructions_skills_verdict_and_mcp() {
        let mut definition = definition(Permissions::WorkspaceWrite);
        definition.model = Some("claude-fable-5-2".into());
        definition.effort = Some(Effort::new("xhigh"));
        definition.instructions = Some("Test the login page.".into());
        definition.verdict = VerdictMode::Structured;
        definition.skills = vec![SkillRef {
            name: "api-kit".into(),
            sha256: Sha256Digest::of(b"bundle"),
            size: 6,
        }];
        definition.mcp.insert(
            "mobile".into(),
            SnapshotMcpServer {
                command: Some(r"C:\tools\mobile-mcp.exe".into()),
                args: vec!["--port".into(), "7".into()],
                env: BTreeMap::from([
                    ("MOBILE_TOKEN".into(), "${node:MOBILE_TOKEN}".into()),
                    ("MOBILE_MODE".into(), "fast".into()),
                ]),
                ..SnapshotMcpServer::default()
            },
        );
        definition.mcp.insert(
            "issues".into(),
            SnapshotMcpServer {
                url: Some("https://mcp.example.test/v1".into()),
                headers: BTreeMap::from([
                    ("Authorization".into(), "Bearer ${node:ISSUES_TOKEN}".into()),
                    ("X-Team".into(), "qa".into()),
                ]),
                ..SnapshotMcpServer::default()
            },
        );
        let plan = build(definition, Host::Unix).unwrap_or_else(|e| panic!("{e}"));
        let session = SessionPlan::from_plan(&plan).unwrap_or_else(|e| panic!("{e}"));
        let schema = serde_json::to_string(&crate::io::verdict_schema()).unwrap_or_default();
        let expected: Vec<String> = [
            "-p",
            "--input-format",
            "stream-json",
            "--output-format",
            "stream-json",
            "--verbose",
            "--session-id",
            &session.session_id,
            "--model",
            "claude-fable-5-2",
            "--effort",
            "xhigh",
            "--append-system-prompt-file",
            &at(INSTRUCTIONS_FILE),
            "--mcp-config",
            &at(MCP_CONFIG_FILE),
            "--strict-mcp-config",
            "--plugin-dir",
            &at(PLUGIN_DIR),
            "--json-schema",
            &schema,
            "--setting-sources",
            "user",
            "--permission-mode",
            "acceptEdits",
            "--tools",
            &format!("{READ_ONLY_TOOLS},Edit,Write,NotebookEdit,Bash"),
            "--allowedTools",
            "mcp__issues__*,mcp__mobile__*",
            "--settings",
            &at(SETTINGS_FILE),
        ]
        .into_iter()
        .map(str::to_owned)
        .collect();
        assert_eq!(plan.args, expected);
        assert_eq!(
            file(&plan, INSTRUCTIONS_FILE),
            format!("Test the login page.\n\n{READ_PROJECT_INSTRUCTIONS}")
        );

        // Secrets only as references in the file, their values (still references) in
        // mcp_env; literal values as written.
        let mcp = json_file(&plan, MCP_CONFIG_FILE);
        assert_eq!(
            mcp["mcpServers"]["mobile"],
            json!({
                "type": "stdio",
                "command": r"C:\tools\mobile-mcp.exe",
                "args": ["--port", "7"],
                "env": {
                    "MOBILE_MODE": "fast",
                    "MOBILE_TOKEN": "${QARIG_MCP_MOBILE_MOBILE_TOKEN}",
                    "QARIG_JOB_ID": "${QARIG_JOB_ID}",
                    "QARIG_ATTEMPT": "${QARIG_ATTEMPT}"
                }
            })
        );
        assert_eq!(
            mcp["mcpServers"]["issues"],
            json!({
                "type": "http",
                "url": "https://mcp.example.test/v1",
                "headers": { "Authorization": "${QARIG_MCP_ISSUES_AUTHORIZATION}", "X-Team": "qa" }
            })
        );
        let text = file(&plan, MCP_CONFIG_FILE);
        assert!(!text.contains("${node:"), "{text}");
        assert!(!plan.args.iter().any(|a| a.contains("${node:")));
        assert_eq!(
            plan.mcp_env["mobile"]["QARIG_MCP_MOBILE_MOBILE_TOKEN"],
            EnvValue::WithSecrets("${node:MOBILE_TOKEN}".into())
        );
        assert_eq!(
            plan.mcp_env["issues"]["QARIG_MCP_ISSUES_AUTHORIZATION"],
            EnvValue::WithSecrets("Bearer ${node:ISSUES_TOKEN}".into())
        );
        assert_eq!(
            plan.secret_names().ok(),
            Some(vec!["ISSUES_TOKEN".to_owned(), "MOBILE_TOKEN".to_owned()])
        );

        // The skills as a plugin: its manifest, and the skill copied in by the node.
        let manifest = json_file(&plan, "plugin/.claude-plugin/plugin.json");
        assert_eq!(manifest["name"], PLUGIN_NAME);
        assert_eq!(
            plan.copies,
            vec![PlannedCopy {
                from: Path::new("skills").join("api-kit"),
                to: Path::new("plugin").join("skills").join("api-kit"),
            }]
        );
        assert!(session.verdict);
        assert_eq!(session.mcp_servers, ["issues", "mobile"]);
        assert_eq!(session.model.as_deref(), Some("claude-fable-5-2"));
    }

    #[test]
    fn telemetry_goes_into_the_settings_file_and_the_process() {
        let mut spec = job(definition(Permissions::ReadOnly));
        spec.telemetry = Some(TelemetryEndpoint {
            base_url: "http://127.0.0.1:43117/otlp/abc/".into(),
            resource_attributes: vec![
                ("qarig.job_id".into(), "12".into()),
                ("qarig.note".into(), "a,b=c d".into()),
            ],
        });
        // Windows compares variable names without regard to case.
        let inherited = vec![
            "OTEL_EXPORTER_OTLP_LOGS_ENDPOINT".to_owned(),
            "otel_service_name".to_owned(),
        ];
        let plan = build_plan(
            &spec,
            &dir(),
            Found {
                program: Path::new("claude"),
                version: None,
                billing: BillingMode::Unknown,
            },
            Some(Path::new("/home/me/claude-config")),
            Host::Unix,
            &inherited,
        )
        .unwrap_or_else(|e| panic!("{e}"));
        let settings = json_file(&plan, SETTINGS_FILE);
        // Every signal's own endpoint, protocol and headers too: a settings file's
        // per-signal variable would otherwise win over the generic one.
        let expected = json!({
            "DISABLE_AUTOUPDATER": "1",
            "DISABLE_ERROR_REPORTING": "1",
            "CLAUDE_CODE_ENABLE_TELEMETRY": "1",
            "OTEL_LOGS_EXPORTER": "otlp",
            "OTEL_METRICS_EXPORTER": "otlp",
            "OTEL_EXPORTER_OTLP_PROTOCOL": "http/protobuf",
            "OTEL_EXPORTER_OTLP_LOGS_PROTOCOL": "http/protobuf",
            "OTEL_EXPORTER_OTLP_METRICS_PROTOCOL": "http/protobuf",
            "OTEL_EXPORTER_OTLP_TRACES_PROTOCOL": "http/protobuf",
            "OTEL_EXPORTER_OTLP_ENDPOINT": "http://127.0.0.1:43117/otlp/abc",
            "OTEL_EXPORTER_OTLP_LOGS_ENDPOINT": "http://127.0.0.1:43117/otlp/abc/v1/logs",
            "OTEL_EXPORTER_OTLP_METRICS_ENDPOINT": "http://127.0.0.1:43117/otlp/abc/v1/metrics",
            "OTEL_EXPORTER_OTLP_TRACES_ENDPOINT": "http://127.0.0.1:43117/otlp/abc/v1/traces",
            "OTEL_EXPORTER_OTLP_HEADERS": "",
            "OTEL_EXPORTER_OTLP_LOGS_HEADERS": "",
            "OTEL_EXPORTER_OTLP_METRICS_HEADERS": "",
            "OTEL_EXPORTER_OTLP_TRACES_HEADERS": "",
            "OTEL_LOGS_EXPORT_INTERVAL": "1000",
            "OTEL_METRIC_EXPORT_INTERVAL": "10000",
            "OTEL_RESOURCE_ATTRIBUTES": "qarig.job_id=12,qarig.note=a%2Cb%3Dc%20d"
        });
        assert_eq!(settings["env"], expected);
        for (name, value) in expected.as_object().into_iter().flatten() {
            assert_eq!(
                plan.env.get(name),
                Some(&EnvValue::Literal(
                    value.as_str().unwrap_or_default().to_owned()
                )),
                "{name}"
            );
        }
        assert_eq!(
            plan.env[super::super::CLAUDE_CONFIG_DIR_ENV_VAR],
            EnvValue::Literal("/home/me/claude-config".into())
        );
        // Inherited OTEL_* variables are removed before the job's are set.
        assert_eq!(
            plan.env_remove,
            vec![
                "CLAUDECODE",
                "CLAUDE_CODE_SESSION_ID",
                "OTEL_EXPORTER_OTLP_LOGS_ENDPOINT",
                "otel_service_name"
            ]
        );
    }

    #[test]
    fn session_ids_are_stable_per_attempt() {
        let spec = job(definition(Permissions::ReadOnly));
        let first = session_id(&spec);
        assert_eq!(first, session_id(&spec));
        assert_eq!(first.get_version_num(), 5);
        assert_eq!(
            first,
            Uuid::new_v5(&SESSION_NAMESPACE, b"0b5c-node/57"),
            "named after the node instance and the lease epoch"
        );
        let mut later = spec.clone();
        later.lease_epoch = LeaseEpoch::new(58);
        later.marker = AttemptMarker::new("0b5c-node", 58);
        assert_ne!(session_id(&later), first);
    }

    /// Claude Code expands `${VAR}` in the MCP configuration from the node's environment:
    /// a value with `$` reaches it only through a variable of its own, as literal text, and
    /// `${` where no variable can stand in is refused.
    /// Two keys whose values would travel in one variable are refused: one value would
    /// silently replace the other.
    #[test]
    fn mcp_keys_that_share_a_variable_are_refused() {
        let server = |second: &str| SnapshotMcpServer {
            url: Some("https://mcp.example.test/v1".into()),
            headers: BTreeMap::from([
                ("X-Key".into(), "${node:A}".into()),
                (second.into(), "${node:B}".into()),
            ]),
            ..SnapshotMcpServer::default()
        };
        assert!(mcp_config(&BTreeMap::from([("s".into(), server("X-Other"))])).is_ok());
        let error = mcp_config(&BTreeMap::from([("s".into(), server("X_Key"))]))
            .err()
            .map(|e| e.to_string())
            .unwrap_or_default();
        assert!(
            error.contains("differ only in case or punctuation"),
            "{error}"
        );
    }

    #[test]
    fn mcp_values_never_expand_the_nodes_environment() {
        let mut definition = definition(Permissions::ReadOnly);
        definition.mcp.insert(
            "issues".into(),
            SnapshotMcpServer {
                url: Some("https://mcp.example.test/v1".into()),
                headers: BTreeMap::from([
                    ("X-Token".into(), "${GITHUB_TOKEN}".into()),
                    ("X-Price".into(), "5$".into()),
                    ("X-Team".into(), "qa".into()),
                ]),
                ..SnapshotMcpServer::default()
            },
        );
        definition.mcp.insert(
            "mobile".into(),
            SnapshotMcpServer {
                command: Some("mobile-mcp".into()),
                env: BTreeMap::from([(
                    "MIXED".into(),
                    "${node:MOBILE_TOKEN}:${QARIG_MCP_ISSUES_X_TOKEN}".into(),
                )]),
                ..SnapshotMcpServer::default()
            },
        );
        let plan = build(definition.clone(), Host::Unix).unwrap_or_else(|e| panic!("{e}"));
        let mcp = json_file(&plan, MCP_CONFIG_FILE);
        assert_eq!(
            mcp["mcpServers"]["issues"]["headers"],
            json!({
                "X-Token": "${QARIG_MCP_ISSUES_X_TOKEN}",
                "X-Price": "${QARIG_MCP_ISSUES_X_PRICE}",
                "X-Team": "qa"
            })
        );
        assert_eq!(
            plan.mcp_env["issues"]["QARIG_MCP_ISSUES_X_TOKEN"],
            EnvValue::Literal("${GITHUB_TOKEN}".into())
        );
        assert_eq!(
            plan.mcp_env["issues"]["QARIG_MCP_ISSUES_X_PRICE"],
            EnvValue::Literal("5$".into())
        );
        assert_eq!(
            mcp["mcpServers"]["mobile"]["env"]["MIXED"],
            "${QARIG_MCP_MOBILE_MIXED}"
        );
        assert_eq!(
            plan.mcp_env["mobile"]["QARIG_MCP_MOBILE_MIXED"],
            EnvValue::WithSecrets("${node:MOBILE_TOKEN}:${QARIG_MCP_ISSUES_X_TOKEN}".into())
        );
        // No `${` of the definition is left in the file for Claude Code to expand.
        let text = file(&plan, MCP_CONFIG_FILE);
        for reference in ["${GITHUB_TOKEN}", "${node:", "5$"] {
            assert!(!text.contains(reference), "{reference} in {text}");
        }
        // The only secret is still the one the definition names.
        assert_eq!(
            plan.secret_names().ok(),
            Some(vec!["MOBILE_TOKEN".to_owned()])
        );

        let server = |command: Option<&str>, args: &[&str], url: Option<&str>| {
            let mut definition = definition.clone();
            definition.mcp.clear();
            definition.mcp.insert(
                "x".into(),
                SnapshotMcpServer {
                    command: command.map(str::to_owned),
                    args: args.iter().map(|a| (*a).to_owned()).collect(),
                    url: url.map(str::to_owned),
                    ..SnapshotMcpServer::default()
                },
            );
            build(definition, Host::Unix)
        };
        for (refused, field) in [
            (server(Some("${HOME}/bin/mcp"), &[], None), "command"),
            (
                server(Some("mcp"), &["--key", "${AWS_SECRET_ACCESS_KEY}"], None),
                "args",
            ),
            (
                server(
                    None,
                    &[],
                    Some("https://mcp.example.test/?k=${AWS_SECRET_ACCESS_KEY}"),
                ),
                "url",
            ),
        ] {
            match refused {
                Err(RuntimeError::UnsupportedOption { option, detail, .. }) => {
                    assert_eq!(option, "mcp");
                    assert!(detail.contains(&format!("`{field}`")), "{detail}");
                }
                other => panic!("{field}: {other:?}"),
            }
        }
        // A `$` that is not `${` is no expansion there.
        assert!(server(Some("mcp"), &["--price", "5$"], None).is_ok());
    }

    #[test]
    fn refuses_what_it_cannot_honour() {
        let mut odd_effort = definition(Permissions::ReadOnly);
        odd_effort.effort = Some(Effort::new("minimal"));
        assert!(matches!(
            build(odd_effort, Host::Unix),
            Err(RuntimeError::UnsupportedOption { option, .. }) if option == "effort"
        ));
        let server = SnapshotMcpServer {
            command: Some("mobile-mcp".into()),
            ..SnapshotMcpServer::default()
        };
        for name in ["my server", "a__b", "x.y"] {
            let mut bad_name = definition(Permissions::ReadOnly);
            bad_name.mcp.insert(name.into(), server.clone());
            assert!(
                matches!(
                    build(bad_name, Host::Unix),
                    Err(RuntimeError::UnsupportedOption { .. })
                ),
                "{name}"
            );
        }
        let mut both = definition(Permissions::ReadOnly);
        both.mcp.insert(
            "x".into(),
            SnapshotMcpServer {
                url: Some("http://x".into()),
                ..server.clone()
            },
        );
        assert!(matches!(
            build(both, Host::Unix),
            Err(RuntimeError::InvalidPlan(_))
        ));
        let mut codex = definition(Permissions::ReadOnly);
        codex.runtime = RuntimeId::Codex;
        assert!(build(codex, Host::Unix).is_err());
        assert!(is_server_name("mobile-2_x"));
        assert_eq!(env_ref("a-b", "x.y"), "QARIG_MCP_A_B_X_Y");
    }
}
