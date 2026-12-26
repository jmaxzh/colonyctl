//! The launch plan of a Codex job: the `codex app-server` command line (spike S1,
//! `docs/validation.md`) and the settings `start` and `send` need.
//!
//! - Per-job MCP servers become `-c mcp_servers.<name>.*` overrides with
//!   `default_tools_approval_mode="approve"`; without it the `never` approval policy
//!   rejects every MCP call. Their environment variables (values, secrets still as
//!   references) go into [`LaunchPlan::mcp_env`] and are forwarded by name with
//!   `env_vars`, together with `QARIG_JOB_ID` and the attempt marker. URL servers get
//!   headers that hold secrets through `env_http_headers`.
//! - `shell_environment_policy.exclude` keeps those variables out of the agent's commands.
//! - Every enabled MCP server of Codex's effective configuration (`config/read` from the
//!   job's working directory: the user's, system, managed and trusted project layers)
//!   that is not part of the job gets `enabled=false`; a server no loaded layer defines
//!   gets nothing, since switching it off would create an entry without a transport,
//!   which stops Codex from starting. Keys are written bare: Codex splits `-c` keys at
//!   dots and does not unquote them, so a quoted name would create a new, invalid entry.
//! - ChatGPT apps, plugins and computer use are switched off, and so are analytics.
//! - An agent with `user_plugins` (ADR 0025) keeps the user's MCP servers and plugins, and
//!   plugins and computer use are switched on. ChatGPT apps stay off.
//! - Telemetry: with an endpoint ([`JobSpec::telemetry`]), Codex's log and metric exporters
//!   send OTLP/HTTP protobuf to `<endpoint>/v1/logs` and `<endpoint>/v1/metrics`
//!   (`otel.exporter={otlp-http={endpoint=...,protocol="binary"}}`, the shape spike S1
//!   verified with `protocol="json"`), traces stay off and prompts are not logged
//!   (`otel.log_user_prompt=false`). The resource attributes go through
//!   `OTEL_RESOURCE_ATTRIBUTES` in the environment, because Codex rejects
//!   `otel.resource_attributes` through `-c`. Without an endpoint all three exporters are
//!   `none`. Either way the `OTEL_*` variables the node inherited are removed from Codex's
//!   environment ([`LaunchPlan::env_remove`]), so that, for example, a per-signal endpoint
//!   in the user's environment cannot send the job's data elsewhere.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use qarig_platform::ATTEMPT_MARKER_ENV_VAR;
use qarig_protocol::domain::{
    Permissions, RuntimeId, SnapshotMcpServer, VerdictMode, node_secret_refs,
};
use qarig_protocol::ids::{AttemptNo, JobId, LeaseEpoch};
use qarig_protocol::usage::TokenCounts;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::RuntimeError;
use crate::job::{JOB_ENV_VAR, JobDir, JobSpec, TelemetryEndpoint};
pub(crate) use crate::plan::inherited_otel_vars;
use crate::plan::{EnvValue, LaunchPlan};

/// The environment variable that carries OpenTelemetry resource attributes.
pub(crate) const OTEL_RESOURCE_ATTRIBUTES: &str = "OTEL_RESOURCE_ATTRIBUTES";

/// The Codex subcommand qarig runs.
pub(crate) const APP_SERVER: &str = "app-server";

/// The name of Codex's configuration file in `CODEX_HOME`.
pub(crate) const CONFIG_FILE_NAME: &str = "config.toml";

/// The file a skill bundle's entry point has.
pub(crate) const SKILL_FILE_NAME: &str = "SKILL.md";

/// What `start` and `send` need beyond the command line, stored in
/// [`LaunchPlan::session`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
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
    /// The working directory (`thread/start` `cwd`).
    pub cwd: PathBuf,
    /// `thread/start` `model`.
    #[serde(default)]
    pub model: Option<String>,
    /// `thread/start` `sandbox`.
    pub sandbox: String,
    /// `thread/start` `developerInstructions`.
    #[serde(default)]
    pub developer_instructions: Option<String>,
    /// `turn/start` `effort`.
    #[serde(default)]
    pub effort: Option<String>,
    /// `turn/start` `outputSchema`, when a structured verdict is requested.
    #[serde(default)]
    pub output_schema: Option<Value>,
    /// `skill` input items of the first turn.
    #[serde(default)]
    pub skills: Vec<SkillInput>,
    /// `skills/extraRoots/set` `extraRoots`.
    #[serde(default)]
    pub skill_roots: Vec<PathBuf>,
    /// The job's MCP servers: the only ones that may be active, unless `user_plugins`.
    #[serde(default)]
    pub mcp_servers: Vec<String>,
    /// Whether the user's own servers and plugins may be active as well.
    #[serde(default)]
    pub user_plugins: bool,
    /// The digest of the user's effective configuration the plan was made from
    /// ([`UserConfig::effective_digest`]), hex; reported for the environment fingerprint.
    #[serde(default)]
    pub effective_config_sha256: Option<String>,
    /// The thread to start as a copy of (`thread/fork`).
    #[serde(default)]
    pub fork: Option<String>,
    /// The tokens that thread had used.
    #[serde(default)]
    pub fork_usage: Option<TokenCounts>,
}

/// A `skill` input item.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct SkillInput {
    /// The skill's name.
    pub name: String,
    /// Its `SKILL.md`.
    pub path: PathBuf,
}

impl SessionPlan {
    /// Reads the settings back from a plan.
    pub(crate) fn from_plan(plan: &LaunchPlan) -> Result<Self, RuntimeError> {
        serde_json::from_value(plan.session.clone())
            .map_err(|e| RuntimeError::InvalidPlan(format!("not a Codex launch plan: {e}")))
    }

    /// The method that establishes the thread.
    pub(crate) fn thread_method(&self) -> &'static str {
        if self.fork.is_some() {
            "thread/fork"
        } else {
            "thread/start"
        }
    }

    /// `thread/start` or `thread/fork` parameters. Codex 0.180 ignores `developerInstructions`
    /// in a copy: the thread keeps those it began with, which are the same definition's.
    pub(crate) fn thread_start_params(&self) -> Value {
        let mut params = json!({
            "cwd": self.cwd,
            "approvalPolicy": "never",
            "sandbox": self.sandbox,
            "ephemeral": false,
        });
        if let Some(model) = &self.model {
            params["model"] = json!(model);
        }
        if let Some(instructions) = &self.developer_instructions {
            params["developerInstructions"] = json!(instructions);
        }
        if let Some(thread) = &self.fork {
            params["threadId"] = json!(thread);
        }
        params
    }

    /// `turn/start` parameters for a prompt; `first` adds the skill items.
    pub(crate) fn turn_start_params(&self, thread_id: &str, prompt: &str, first: bool) -> Value {
        let mut input = vec![json!({ "type": "text", "text": prompt })];
        if first {
            input.extend(
                self.skills.iter().map(
                    |skill| json!({ "type": "skill", "name": skill.name, "path": skill.path }),
                ),
            );
        }
        let mut params = json!({ "threadId": thread_id, "input": input });
        if let Some(effort) = &self.effort {
            params["effort"] = json!(effort);
        }
        if let Some(schema) = &self.output_schema {
            params["outputSchema"] = schema.clone();
        }
        params
    }
}

/// The largest Codex configuration file read without `config/read`.
pub(crate) const MAX_CONFIG_BYTES: u64 = 1024 * 1024;

/// What the runtime needs to know of the user's Codex configuration.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct UserConfig {
    /// MCP servers configured in the user's `config.toml` files.
    pub mcp_servers: BTreeSet<String>,
    /// The user's own `shell_environment_policy.exclude` patterns, kept when qarig
    /// adds its own.
    pub shell_exclude: Vec<String>,
    /// Whether the user's configuration sets `shell_environment_policy.filters`, which
    /// Codex does not allow together with `exclude`.
    pub shell_filters: bool,
    /// The digest of Codex's effective configuration with secrets masked
    /// ([`crate::fingerprint::json_digest`]), when `config/read` answered; the session
    /// reports it for the environment fingerprint.
    pub effective_digest: Option<qarig_protocol::Sha256Digest>,
    /// Whether the configuration sends requests to a provider of the user's own
    /// (`model_provider`), whose models have other names.
    pub own_provider: bool,
    /// The model for a definition that names none: the newest of the Sol family. `None`
    /// leaves the choice to Codex.
    pub automatic_model: Option<String>,
}

impl UserConfig {
    /// What Codex's effective configuration (`config/read`'s `config`, every layer
    /// merged as Codex sees it from the job's working directory) says: the MCP servers
    /// that are enabled, and the shell environment policy.
    pub(crate) fn from_effective(config: &Value) -> Self {
        let mut user = Self {
            effective_digest: Some(crate::fingerprint::json_digest(
                config,
                &crate::Redactor::default(),
            )),
            ..Self::default()
        };
        if let Some(servers) = config.get("mcp_servers").and_then(Value::as_object) {
            user.mcp_servers.extend(
                servers
                    .iter()
                    .filter(|(_, server)| server.get("enabled") != Some(&Value::Bool(false)))
                    .map(|(name, _)| name.clone()),
            );
        }
        if let Some(policy) = config
            .get("shell_environment_policy")
            .and_then(Value::as_object)
        {
            if let Some(exclude) = policy.get("exclude").and_then(Value::as_array) {
                user.shell_exclude
                    .extend(exclude.iter().filter_map(Value::as_str).map(str::to_owned));
            }
            user.shell_filters = policy.get("filters").is_some_and(|f| !f.is_null());
        }
        user.own_provider = config
            .get("model_provider")
            .and_then(Value::as_str)
            .is_some_and(is_own_provider);
        user
    }

    /// Reads the configuration files that exist among `paths` (`CODEX_HOME/config.toml`
    /// and the working directory's `.codex/config.toml`). A missing file is no error.
    /// Only for a Codex without `config/read`: it misses Codex's other layers.
    ///
    /// A file in the working directory comes from the repository: only a regular file of
    /// at most [`MAX_CONFIG_BYTES`] is read, and a parse error names the position and
    /// the reason, never the file's text (the error reaches the hub as a rejection's
    /// detail).
    pub(crate) fn read(paths: &[PathBuf]) -> Result<Self, RuntimeError> {
        use std::io::Read;
        let mut config = Self::default();
        for path in paths {
            let meta = match std::fs::symlink_metadata(path) {
                Ok(meta) => meta,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => return Err(RuntimeError::io("read", path, e)),
            };
            if !meta.is_file() {
                return Err(RuntimeError::InvalidPlan(format!(
                    "{} is not a regular file",
                    path.display()
                )));
            }
            if meta.len() > MAX_CONFIG_BYTES {
                return Err(RuntimeError::InvalidPlan(format!(
                    "{} is larger than {MAX_CONFIG_BYTES} bytes",
                    path.display()
                )));
            }
            let mut text = String::new();
            std::fs::File::open(path)
                .and_then(|file| file.take(MAX_CONFIG_BYTES).read_to_string(&mut text))
                .map_err(|e| RuntimeError::io("read", path, e))?;
            config.add(&text).map_err(|e| {
                let at = match e.span() {
                    Some(span) => {
                        let before = text.get(..span.start).unwrap_or(&text);
                        let line = before.matches('\n').count() + 1;
                        let column =
                            before.rsplit('\n').next().map_or(0, |l| l.chars().count()) + 1;
                        format!(" at line {line}, column {column}")
                    }
                    None => String::new(),
                };
                RuntimeError::InvalidPlan(format!(
                    "cannot read {}{at}: {}",
                    path.display(),
                    e.message()
                ))
            })?;
        }
        Ok(config)
    }

    /// Adds what one `config.toml` says.
    pub(crate) fn add(&mut self, text: &str) -> Result<(), toml::de::Error> {
        let table: toml::Table = text.parse()?;
        if let Some(servers) = table.get("mcp_servers").and_then(toml::Value::as_table) {
            self.mcp_servers.extend(servers.keys().cloned());
        }
        if let Some(policy) = table
            .get("shell_environment_policy")
            .and_then(toml::Value::as_table)
        {
            if let Some(exclude) = policy.get("exclude").and_then(toml::Value::as_array) {
                self.shell_exclude.extend(
                    exclude
                        .iter()
                        .filter_map(toml::Value::as_str)
                        .map(str::to_owned),
                );
            }
            self.shell_filters |= policy.contains_key("filters");
        }
        // A later file wins, as in Codex.
        if let Some(provider) = table.get("model_provider").and_then(toml::Value::as_str) {
            self.own_provider = is_own_provider(provider);
        }
        Ok(())
    }
}

/// Whether a `model_provider` is not Codex's built-in one.
fn is_own_provider(provider: &str) -> bool {
    provider != "openai"
}

/// Builds the launch plan for `job` from what `prepare` found: the program, Codex's
/// configuration directory when qarig sets it, the user's configuration and the names
/// of the `OTEL_*` variables in the node's environment ([`inherited_otel_vars`]). Pure:
/// touches no files and reads no environment.
pub(crate) fn build_plan(
    job: &JobSpec,
    dir: &JobDir,
    program: &Path,
    codex_home: Option<&Path>,
    user: &UserConfig,
    inherited_otel: &[String],
) -> Result<LaunchPlan, RuntimeError> {
    let definition = job.definition();
    if definition.runtime != RuntimeId::Codex {
        return Err(RuntimeError::InvalidPlan(format!(
            "the Codex runtime cannot run a `{}` definition",
            definition.runtime
        )));
    }

    // Codex, its commands and `cmd.exe` get the plain form: `cmd.exe` refuses a `\\?\`
    // working directory, and Codex compares paths lexically.
    let cwd = qarig_platform::paths::plain(&job.working_dir);
    let mut env: BTreeMap<String, EnvValue> = job.base_env().into_iter().collect();
    if let Some(home) = codex_home {
        env.insert(
            super::CODEX_HOME_ENV_VAR.to_owned(),
            EnvValue::Literal(home.to_string_lossy().into_owned()),
        );
    }
    if let Some(telemetry) = &job.telemetry {
        env.insert(
            OTEL_RESOURCE_ATTRIBUTES.to_owned(),
            EnvValue::Literal(resource_attributes(&telemetry.resource_attributes)),
        );
    }
    // Removed before `env` is applied; a variable qarig sets itself is not listed.
    let mut env_remove: Vec<String> = inherited_otel
        .iter()
        .filter(|name| !env.keys().any(|set| set.eq_ignore_ascii_case(name)))
        .cloned()
        .collect();
    env_remove.sort();
    env_remove.dedup();

    let mut args = Vec::new();
    let mut mcp_env = BTreeMap::new();
    for (name, server) in &definition.mcp {
        if !is_bare_key(name) {
            return Err(unsupported(
                "mcp",
                format!(
                    "the MCP server name `{name}` must consist of letters, digits, `_` and `-`"
                ),
            ));
        }
        if user.mcp_servers.contains(name) {
            return Err(unsupported(
                "mcp",
                format!(
                    "an MCP server named `{name}` is also configured in the user's Codex configuration; \
                     a job's server would be merged with it"
                ),
            ));
        }
        let vars = job_server_args(name, server, &mut args)?;
        mcp_env.insert(name.clone(), vars);
    }

    let mut exclude: BTreeSet<String> = mcp_env
        .values()
        .flat_map(|vars: &BTreeMap<String, EnvValue>| vars.keys().cloned())
        .collect();
    if !exclude.is_empty() {
        if user.shell_filters {
            return Err(unsupported(
                "mcp",
                "the user's Codex configuration sets `shell_environment_policy.filters`, so the MCP \
                 servers' variables cannot be hidden from the agent's commands"
                    .to_owned(),
            ));
        }
        exclude.extend(user.shell_exclude.iter().cloned());
        push(
            &mut args,
            "shell_environment_policy.exclude",
            toml_array(exclude.iter().map(String::as_str)),
        );
    }

    for name in user
        .mcp_servers
        .iter()
        .filter(|n| !definition.user_plugins && !definition.mcp.contains_key(*n))
    {
        if !is_bare_key(name) {
            return Err(unsupported(
                "mcp",
                format!(
                    "the user's Codex configuration has an MCP server `{name}` whose name cannot be \
                     written as a bare key, so it cannot be switched off for the job"
                ),
            ));
        }
        push(
            &mut args,
            &format!("mcp_servers.{name}.enabled"),
            "false".to_owned(),
        );
    }
    args.extend(job_isolation_args(
        job.telemetry.as_ref(),
        definition.user_plugins,
    ));
    // Codex's commands get the job id and the attempt marker whatever the user's
    // `shell_environment_policy` keeps (`inherit = "core"`, `include_only`): the node
    // finds a command's processes by the marker (on Unix they leave Codex's process
    // group), and the job id guards against dispatching from inside a job. Dotted keys
    // add to the user's own `set` table.
    for (name, value) in job.base_env() {
        if let EnvValue::Literal(value) = value {
            push(
                &mut args,
                &format!("shell_environment_policy.set.{name}"),
                toml_str(&value),
            );
        }
    }
    args.push(APP_SERVER.to_owned());

    let mut skills = Vec::new();
    for skill in &definition.skills {
        let skill_dir = dir.skill_dir(&skill.name).ok_or_else(|| {
            RuntimeError::InvalidPlan(format!("`{}` is not a valid skill name", skill.name))
        })?;
        skills.push(SkillInput {
            name: skill.name.clone(),
            path: skill_dir.join(SKILL_FILE_NAME),
        });
    }
    let skill_roots = if skills.is_empty() {
        Vec::new()
    } else {
        vec![dir.skills_dir()]
    };

    let session = SessionPlan {
        job: job.job,
        attempt: job.attempt,
        lease_epoch: job.lease_epoch,
        job_dir: dir.path().to_path_buf(),
        cwd: cwd.clone(),
        model: definition
            .model
            .clone()
            .or_else(|| user.automatic_model.clone()),
        sandbox: sandbox_mode(definition.permissions).to_owned(),
        developer_instructions: definition.instructions.clone(),
        effort: definition.effort.as_ref().map(|e| e.as_str().to_owned()),
        output_schema: (definition.verdict == VerdictMode::Structured).then(verdict_schema),
        skills,
        skill_roots,
        mcp_servers: definition.mcp.keys().cloned().collect(),
        user_plugins: definition.user_plugins,
        effective_config_sha256: user.effective_digest.map(|d| d.to_hex()),
        fork: job.fork.as_ref().map(|f| f.session.session_id.to_string()),
        fork_usage: job.fork.as_ref().and_then(|f| f.usage),
    };
    let plan = LaunchPlan {
        runtime: RuntimeId::Codex,
        program: program.to_path_buf(),
        args,
        env,
        mcp_env,
        env_remove,
        cwd,
        files: Vec::new(),
        copies: Vec::new(),
        session: serde_json::to_value(&session).map_err(|e| {
            RuntimeError::InvalidPlan(format!("cannot encode the session settings: {e}"))
        })?,
    };
    plan.validate()?;
    Ok(plan)
}

/// The `-c` overrides of one job MCP server; returns its environment variables.
fn job_server_args(
    name: &str,
    server: &SnapshotMcpServer,
    args: &mut Vec<String>,
) -> Result<BTreeMap<String, EnvValue>, RuntimeError> {
    let key = |field: &str| format!("mcp_servers.{name}.{field}");
    let mut vars = BTreeMap::new();
    for value in server.env.values().chain(server.headers.values()) {
        node_secret_refs(value).map_err(|e| RuntimeError::InvalidPlan(e.to_string()))?;
    }
    match (&server.command, &server.url) {
        (Some(command), None) => {
            push(args, &key("command"), toml_str(command));
            if !server.args.is_empty() {
                push(
                    args,
                    &key("args"),
                    toml_array(server.args.iter().map(String::as_str)),
                );
            }
            for (var, value) in &server.env {
                vars.insert(var.clone(), EnvValue::from_definition(value));
            }
            let forwarded = vars
                .keys()
                .map(String::as_str)
                .chain([JOB_ENV_VAR, ATTEMPT_MARKER_ENV_VAR]);
            push(args, &key("env_vars"), toml_array(forwarded));
        }
        (None, Some(url)) => {
            push(args, &key("url"), toml_str(url));
            let mut literal = BTreeMap::new();
            let mut from_env = BTreeMap::new();
            for (header, value) in &server.headers {
                match EnvValue::from_definition(value) {
                    EnvValue::WithSecrets(template) => {
                        let var = header_env_var(name, header);
                        from_env.insert(header.as_str(), var.clone());
                        vars.insert(var, EnvValue::WithSecrets(template));
                    }
                    _ => {
                        literal.insert(header.as_str(), value.as_str());
                    }
                }
            }
            if !literal.is_empty() {
                push(args, &key("http_headers"), toml_inline_table(&literal));
            }
            if !from_env.is_empty() {
                let from_env: BTreeMap<&str, &str> =
                    from_env.iter().map(|(h, v)| (*h, v.as_str())).collect();
                push(args, &key("env_http_headers"), toml_inline_table(&from_env));
            }
        }
        _ => {
            return Err(RuntimeError::InvalidPlan(format!(
                "MCP server `{name}` must set exactly one of `command` or `url`"
            )));
        }
    }
    push(
        args,
        &key("default_tools_approval_mode"),
        toml_str("approve"),
    );
    Ok(vars)
}

/// The overrides every Codex process qarig starts gets: no ChatGPT apps, plugins or
/// computer use, no analytics, no telemetry exporters, and a `workspace-write` sandbox
/// that writes only the working directory, without network access, whatever the
/// user's or a project's `sandbox_workspace_write` says.
pub(crate) fn isolation_args() -> Vec<String> {
    job_isolation_args(None, false)
}

/// [`isolation_args`] for a job: with a telemetry endpoint, the log and metric exporters
/// send OTLP/HTTP protobuf to it and prompts are not logged; traces stay off. With
/// `user_plugins`, plugins and computer use are on, and which plugins load is the user's
/// configuration; ChatGPT apps, which include payments, are off in every case.
fn job_isolation_args(telemetry: Option<&TelemetryEndpoint>, user_plugins: bool) -> Vec<String> {
    let exporter = |signal: &str| match telemetry {
        Some(endpoint) => format!(
            "{{otlp-http={{endpoint={},protocol=\"binary\"}}}}",
            toml_str(&format!("{}/v1/{signal}", endpoint.base_url))
        ),
        None => toml_str("none"),
    };
    let mut args = Vec::new();
    push(&mut args, "features.apps", "false".to_owned());
    push(&mut args, "features.plugins", user_plugins.to_string());
    push(&mut args, "features.computer_use", user_plugins.to_string());
    push(&mut args, "apps._default.enabled", "false".to_owned());
    if !user_plugins {
        push(&mut args, "plugins._default.enabled", "false".to_owned());
    }
    for (key, value) in [
        ("analytics.enabled", "false".to_owned()),
        ("otel.exporter", exporter("logs")),
        ("otel.metrics_exporter", exporter("metrics")),
        ("otel.trace_exporter", toml_str("none")),
    ] {
        push(&mut args, key, value);
    }
    if telemetry.is_some() {
        push(&mut args, "otel.log_user_prompt", "false".to_owned());
    }
    for (key, value) in [
        ("sandbox_workspace_write.writable_roots", "[]"),
        ("sandbox_workspace_write.network_access", "false"),
    ] {
        push(&mut args, key, value.to_owned());
    }
    args
}

/// `OTEL_RESOURCE_ATTRIBUTES` for `attributes`: `key=value` pairs separated by commas,
/// with every byte outside letters, digits and `-._~` percent-encoded (the variable's
/// values are W3C Baggage values).
pub(crate) fn resource_attributes(attributes: &[(String, String)]) -> String {
    let encode = |text: &str| -> String {
        text.bytes()
            .map(|b| {
                if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
                    char::from(b).to_string()
                } else {
                    format!("%{b:02X}")
                }
            })
            .collect()
    };
    attributes
        .iter()
        .map(|(key, value)| format!("{}={}", encode(key), encode(value)))
        .collect::<Vec<_>>()
        .join(",")
}

fn push(args: &mut Vec<String>, key: &str, value: String) {
    args.push("-c".to_owned());
    args.push(format!("{key}={value}"));
}

fn unsupported(option: &str, detail: String) -> RuntimeError {
    RuntimeError::UnsupportedOption {
        runtime: RuntimeId::Codex,
        option: option.to_owned(),
        detail,
    }
}

/// Codex's sandbox mode for a permission level.
pub(crate) fn sandbox_mode(permissions: Permissions) -> &'static str {
    match permissions {
        Permissions::ReadOnly => "read-only",
        Permissions::WorkspaceWrite => "workspace-write",
        Permissions::FullAccess => "danger-full-access",
    }
}

/// The JSON Schema of the verdict report, as `outputSchema` wants it
/// ([`crate::io::verdict_schema`]).
pub(crate) fn verdict_schema() -> Value {
    crate::io::verdict_schema()
}

/// Whether `key` can be written as a bare TOML key.
pub(crate) fn is_bare_key(key: &str) -> bool {
    !key.is_empty()
        && key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// The environment variable that carries a header of a URL server.
fn header_env_var(server: &str, header: &str) -> String {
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
    format!("QARIG_MCP_{}_{}", clean(server), clean(header))
}

/// A TOML basic string.
pub(crate) fn toml_str(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    out.push('"');
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            c if c.is_control() => out.push_str(&format!("\\u{:04X}", u32::from(c))),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn toml_array<'a>(items: impl IntoIterator<Item = &'a str>) -> String {
    let items: Vec<String> = items.into_iter().map(toml_str).collect();
    format!("[{}]", items.join(","))
}

fn toml_inline_table(entries: &BTreeMap<&str, &str>) -> String {
    let entries: Vec<String> = entries
        .iter()
        .map(|(key, value)| format!("{}={}", toml_str(key), toml_str(value)))
        .collect();
    format!("{{{}}}", entries.join(","))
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

    fn definition() -> ResolvedAgentDef {
        ResolvedAgentDef {
            runtime: RuntimeId::Codex,
            model: Some("gpt-6.2-sol".into()),
            effort: Some(Effort::new("medium")),
            instructions: Some("Test the login page.".into()),
            skills: vec![],
            mcp: BTreeMap::new(),
            permissions: Permissions::WorkspaceWrite,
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
            agent: AgentDefSnapshot::new(AgentName::new("android-tester"), false, definition)
                .unwrap_or_else(|e| panic!("{e}")),
            prompt: "Check the login page.".into(),
            working_dir: PathBuf::from("/work/app"),
            telemetry: None,
            timeout: None,
            marker: AttemptMarker::new("node-1", 57),
            fork: None,
        }
    }

    fn args_of(plan: &LaunchPlan) -> Vec<&str> {
        plan.args.iter().map(String::as_str).collect()
    }

    /// The job id and the attempt marker, forced into the environment of Codex's
    /// commands.
    const JOB_MARKERS: [&str; 4] = [
        "-c",
        r#"shell_environment_policy.set.QARIG_JOB_ID="12""#,
        "-c",
        r#"shell_environment_policy.set.QARIG_ATTEMPT="node-1-57""#,
    ];

    const ISOLATION: [&str; 22] = [
        "-c",
        "features.apps=false",
        "-c",
        "features.plugins=false",
        "-c",
        "features.computer_use=false",
        "-c",
        "apps._default.enabled=false",
        "-c",
        "plugins._default.enabled=false",
        "-c",
        "analytics.enabled=false",
        "-c",
        r#"otel.exporter="none""#,
        "-c",
        r#"otel.metrics_exporter="none""#,
        "-c",
        r#"otel.trace_exporter="none""#,
        "-c",
        "sandbox_workspace_write.writable_roots=[]",
        "-c",
        "sandbox_workspace_write.network_access=false",
    ];

    /// A resolved `\\?\` working directory reaches Codex in its plain form, as the
    /// process's working directory and as `thread/start`'s `cwd`.
    #[cfg(windows)]
    #[test]
    fn the_working_directory_is_given_in_plain_form() {
        let mut spec = job(definition());
        spec.working_dir = PathBuf::from(r"\\?\C:\work\app");
        let plan = build_plan(
            &spec,
            &JobDir::new(r"C:\data\jobs\12-1-57"),
            Path::new(r"C:\bin\codex.exe"),
            None,
            &UserConfig::default(),
            &[],
        )
        .unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(plan.cwd, PathBuf::from(r"C:\work\app"));
        let session = SessionPlan::from_plan(&plan).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(session.thread_start_params()["cwd"], r"C:\work\app");
    }

    /// An agent with `user_plugins`: the user's servers are not switched off, plugins and
    /// computer use are on, ChatGPT apps stay off. The job's own servers are added as always.
    #[test]
    fn golden_args_with_the_users_plugins() {
        let mut definition = definition();
        definition.permissions = Permissions::FullAccess;
        definition.mcp.insert(
            "mobile".into(),
            SnapshotMcpServer {
                command: Some("mobile-mcp".into()),
                ..SnapshotMcpServer::default()
            },
        );
        let mut user = UserConfig::default();
        // A name that cannot be switched off matters only when it has to be.
        user.add(
            "[mcp_servers.node_repl]\ncommand = \"node\"\n[mcp_servers.\"a b\"]\ncommand = \"x\"\n",
        )
        .unwrap_or_else(|e| panic!("{e}"));
        let plan = |definition: &ResolvedAgentDef| {
            build_plan(
                &job(definition.clone()),
                &JobDir::new("/data/jobs/12-1-57"),
                Path::new("/bin/codex"),
                None,
                &user,
                &[],
            )
        };
        assert!(plan(&definition).is_err(), "`a b` cannot be switched off");
        definition.user_plugins = true;
        let with_plugins = plan(&definition).unwrap_or_else(|e| panic!("{e}"));
        let mut expected: Vec<&str> = vec![
            "-c",
            r#"mcp_servers.mobile.command="mobile-mcp""#,
            "-c",
            r#"mcp_servers.mobile.env_vars=["QARIG_JOB_ID","QARIG_ATTEMPT"]"#,
            "-c",
            r#"mcp_servers.mobile.default_tools_approval_mode="approve""#,
            "-c",
            "features.apps=false",
            "-c",
            "features.plugins=true",
            "-c",
            "features.computer_use=true",
            "-c",
            "apps._default.enabled=false",
        ];
        expected.extend(&ISOLATION[10..]);
        expected.extend(JOB_MARKERS);
        expected.push("app-server");
        assert_eq!(args_of(&with_plugins), expected);
        let session = SessionPlan::from_plan(&with_plugins).unwrap_or_else(|e| panic!("{e}"));
        assert!(session.user_plugins);
        assert_eq!(session.mcp_servers, ["mobile"]);
        // A server of the same name would be merged with the user's.
        user.add("[mcp_servers.mobile]\ncommand = \"mine\"\n")
            .unwrap_or_else(|e| panic!("{e}"));
        assert!(
            build_plan(
                &job(definition),
                &JobDir::new("/data/jobs/12-1-57"),
                Path::new("/bin/codex"),
                None,
                &user,
                &[],
            )
            .is_err()
        );
    }

    #[test]
    fn golden_args_without_mcp_servers() {
        let dir = JobDir::new("/data/jobs/12-1-57");
        let plan = build_plan(
            &job(definition()),
            &dir,
            Path::new("/bin/codex"),
            None,
            &UserConfig::default(),
            &[],
        )
        .unwrap_or_else(|e| panic!("{e}"));
        let mut expected: Vec<&str> = ISOLATION.to_vec();
        expected.extend(JOB_MARKERS);
        expected.push("app-server");
        assert_eq!(args_of(&plan), expected);
        assert!(plan.mcp_env.is_empty());
        assert_eq!(plan.env.len(), 2);
        assert_eq!(plan.env[JOB_ENV_VAR], EnvValue::Literal("12".into()));
        assert_eq!(
            plan.env[ATTEMPT_MARKER_ENV_VAR],
            EnvValue::Literal("node-1-57".into())
        );
    }

    #[test]
    fn golden_args_with_job_servers_and_user_servers() {
        let mut definition = definition();
        definition.verdict = VerdictMode::Structured;
        definition.mcp.insert(
            "mobile".into(),
            SnapshotMcpServer {
                command: Some(r"C:\tools\mobile-mcp.exe".into()),
                args: vec!["--port".into(), "7\"1".into()],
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
        let mut user = UserConfig::default();
        user.add(
            "model = \"x\"\n[mcp_servers.node_repl]\ncommand = \"node\"\n[mcp_servers.computer-use]\nurl = \"http://x\"\n\
             [shell_environment_policy]\nexclude = [\"AWS_*\"]\n",
        )
        .unwrap_or_else(|e| panic!("{e}"));
        let dir = JobDir::new("/data/jobs/12-1-57");
        let plan = build_plan(
            &job(definition),
            &dir,
            Path::new("/bin/codex"),
            Some(Path::new("/home/u/.codex")),
            &user,
            &[],
        )
        .unwrap_or_else(|e| panic!("{e}"));

        let mut expected: Vec<&str> = vec![
            "-c",
            r#"mcp_servers.issues.url="https://mcp.example.test/v1""#,
            "-c",
            r#"mcp_servers.issues.http_headers={"X-Team"="qa"}"#,
            "-c",
            r#"mcp_servers.issues.env_http_headers={"Authorization"="QARIG_MCP_ISSUES_AUTHORIZATION"}"#,
            "-c",
            r#"mcp_servers.issues.default_tools_approval_mode="approve""#,
            "-c",
            r#"mcp_servers.mobile.command="C:\\tools\\mobile-mcp.exe""#,
            "-c",
            r#"mcp_servers.mobile.args=["--port","7\"1"]"#,
            "-c",
            r#"mcp_servers.mobile.env_vars=["MOBILE_MODE","MOBILE_TOKEN","QARIG_JOB_ID","QARIG_ATTEMPT"]"#,
            "-c",
            r#"mcp_servers.mobile.default_tools_approval_mode="approve""#,
            "-c",
            r#"shell_environment_policy.exclude=["AWS_*","MOBILE_MODE","MOBILE_TOKEN","QARIG_MCP_ISSUES_AUTHORIZATION"]"#,
            "-c",
            "mcp_servers.computer-use.enabled=false",
            "-c",
            "mcp_servers.node_repl.enabled=false",
        ];
        expected.extend(ISOLATION);
        expected.extend(JOB_MARKERS);
        expected.push("app-server");
        assert_eq!(args_of(&plan), expected);

        // Values never appear on the command line, secrets stay references.
        assert!(
            !plan
                .args
                .iter()
                .any(|a| a.contains("${node:") || a.contains("fast"))
        );
        assert_eq!(
            plan.mcp_env["mobile"]["MOBILE_TOKEN"],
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
        assert_eq!(
            plan.env["CODEX_HOME"],
            EnvValue::Literal("/home/u/.codex".into())
        );

        let session = SessionPlan::from_plan(&plan).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(
            session.mcp_servers,
            vec!["issues".to_owned(), "mobile".to_owned()]
        );
        assert_eq!(session.sandbox, "workspace-write");
        assert_eq!(session.output_schema, Some(verdict_schema()));
        let start = session.thread_start_params();
        assert_eq!(start["approvalPolicy"], "never");
        assert_eq!(start["model"], "gpt-6.2-sol");
        assert_eq!(start["developerInstructions"], "Test the login page.");
        let turn = session.turn_start_params("thread-1", "go", true);
        assert_eq!(turn["effort"], "medium");
        assert_eq!(
            turn["outputSchema"]["required"],
            json!(["verdict", "summary"])
        );
        assert_eq!(turn["input"], json!([{ "type": "text", "text": "go" }]));
    }

    /// With a telemetry endpoint, Codex's log and metric exporters send protobuf to it,
    /// prompts are not logged, traces stay off, the resource attributes go through the
    /// environment, and inherited `OTEL_*` variables are removed.
    #[test]
    fn golden_args_with_a_telemetry_endpoint() {
        let mut spec = job(definition());
        spec.telemetry = Some(TelemetryEndpoint {
            base_url: "http://127.0.0.1:43117/otlp/0a1b".into(),
            resource_attributes: vec![
                ("qarig.job_id".into(), "12".into()),
                ("qarig.attempt".into(), "1".into()),
            ],
        });
        let inherited = [
            "OTEL_EXPORTER_OTLP_LOGS_ENDPOINT".to_owned(),
            "otel_service_name".to_owned(),
            "OTEL_RESOURCE_ATTRIBUTES".to_owned(),
        ];
        let plan = build_plan(
            &spec,
            &JobDir::new("/data/jobs/12-1-57"),
            Path::new("/bin/codex"),
            None,
            &UserConfig::default(),
            &inherited,
        )
        .unwrap_or_else(|e| panic!("{e}"));
        let mut expected: Vec<&str> = ISOLATION[..12].to_vec();
        expected.extend([
            "-c",
            r#"otel.exporter={otlp-http={endpoint="http://127.0.0.1:43117/otlp/0a1b/v1/logs",protocol="binary"}}"#,
            "-c",
            r#"otel.metrics_exporter={otlp-http={endpoint="http://127.0.0.1:43117/otlp/0a1b/v1/metrics",protocol="binary"}}"#,
            "-c",
            r#"otel.trace_exporter="none""#,
            "-c",
            "otel.log_user_prompt=false",
        ]);
        expected.extend(&ISOLATION[18..]);
        expected.extend(JOB_MARKERS);
        expected.push("app-server");
        assert_eq!(args_of(&plan), expected);
        assert_eq!(
            plan.env[OTEL_RESOURCE_ATTRIBUTES],
            EnvValue::Literal("qarig.job_id=12,qarig.attempt=1".into())
        );
        // Removed before `env` is applied; the variable qarig sets is not listed.
        assert_eq!(
            plan.env_remove,
            vec![
                "OTEL_EXPORTER_OTLP_LOGS_ENDPOINT".to_owned(),
                "otel_service_name".to_owned()
            ]
        );
        // Every override is TOML that Codex parses, the exporter a table naming the URL.
        for pair in plan.args.iter().filter(|a| a.contains('=')) {
            let (key, value) = pair.split_once('=').unwrap_or_default();
            let table: toml::Table = format!("v = {value}")
                .parse()
                .unwrap_or_else(|e| panic!("{key}: {e}"));
            if key == "otel.metrics_exporter" {
                let http = &table["v"]["otlp-http"];
                assert_eq!(
                    http["endpoint"].as_str(),
                    Some("http://127.0.0.1:43117/otlp/0a1b/v1/metrics")
                );
                assert_eq!(http["protocol"].as_str(), Some("binary"));
            }
        }

        // Without an endpoint the exporters stay off, and inherited variables still go.
        let plan = build_plan(
            &job(definition()),
            &JobDir::new("/data/jobs/12-1-57"),
            Path::new("/bin/codex"),
            None,
            &UserConfig::default(),
            &inherited,
        )
        .unwrap_or_else(|e| panic!("{e}"));
        assert!(args_of(&plan).starts_with(&ISOLATION));
        assert!(!plan.env.contains_key(OTEL_RESOURCE_ATTRIBUTES));
        assert_eq!(plan.env_remove.len(), 3);
    }

    #[test]
    fn otel_variables_and_resource_attributes() {
        let vars = ["PATH", "OTEL_X", "Otel_Y", "OTE", "XOTEL_", "OTEL_"];
        assert_eq!(
            inherited_otel_vars(vars),
            vec!["OTEL_X".to_owned(), "Otel_Y".to_owned(), "OTEL_".to_owned()]
        );
        assert_eq!(
            resource_attributes(&[
                ("qarig.job_id".into(), "7".into()),
                ("k".into(), "x y,z=%".into()),
            ]),
            "qarig.job_id=7,k=x%20y%2Cz%3D%25"
        );
    }

    #[test]
    fn skills_become_roots_and_input_items() {
        let mut definition = definition();
        definition.skills = vec![SkillRef {
            name: "api-test-kit".into(),
            sha256: Sha256Digest::of(b"bundle"),
            size: 6,
        }];
        let dir = JobDir::new("/data/jobs/12-1-57");
        let plan = build_plan(
            &job(definition),
            &dir,
            Path::new("codex"),
            None,
            &UserConfig::default(),
            &[],
        )
        .unwrap_or_else(|e| panic!("{e}"));
        let session = SessionPlan::from_plan(&plan).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(session.skill_roots, vec![dir.skills_dir()]);
        let first = session.turn_start_params("t", "go", true);
        assert_eq!(first["input"][1]["type"], "skill");
        assert_eq!(first["input"][1]["name"], "api-test-kit");
        assert_eq!(
            first["input"][1]["path"],
            json!(dir.skills_dir().join("api-test-kit").join("SKILL.md"))
        );
        let later = session.turn_start_params("t", "again", false);
        assert_eq!(later["input"].as_array().map(Vec::len), Some(1));
        assert!(later.get("outputSchema").is_none());
    }

    #[test]
    fn refuses_what_it_cannot_honour() {
        let dir = JobDir::new("/data/jobs/12-1-57");
        let server = SnapshotMcpServer {
            command: Some("mobile-mcp".into()),
            ..SnapshotMcpServer::default()
        };
        let build = |definition: ResolvedAgentDef, user: &UserConfig| {
            build_plan(&job(definition), &dir, Path::new("codex"), None, user, &[])
        };

        let mut quoted = definition();
        quoted.mcp.insert("my server".into(), server.clone());
        assert!(matches!(
            build(quoted, &UserConfig::default()),
            Err(RuntimeError::UnsupportedOption { .. })
        ));

        let mut clash = definition();
        clash.mcp.insert("mobile".into(), server.clone());
        let mut user = UserConfig::default();
        user.mcp_servers.insert("mobile".into());
        assert!(matches!(
            build(clash.clone(), &user),
            Err(RuntimeError::UnsupportedOption { .. })
        ));

        let mut odd_user = UserConfig::default();
        odd_user.mcp_servers.insert("odd.name".into());
        assert!(matches!(
            build(definition(), &odd_user),
            Err(RuntimeError::UnsupportedOption { .. })
        ));

        let filtered = UserConfig {
            shell_filters: true,
            ..UserConfig::default()
        };
        let mut with_env = definition();
        with_env.mcp.insert(
            "mobile".into(),
            SnapshotMcpServer {
                env: BTreeMap::from([("TOKEN".into(), "x".into())]),
                ..server.clone()
            },
        );
        assert!(matches!(
            build(with_env, &filtered),
            Err(RuntimeError::UnsupportedOption { .. })
        ));

        let mut both = definition();
        both.mcp.insert(
            "x".into(),
            SnapshotMcpServer {
                url: Some("http://x".into()),
                ..server.clone()
            },
        );
        assert!(matches!(
            build(both, &UserConfig::default()),
            Err(RuntimeError::InvalidPlan(_))
        ));

        let mut twice = definition();
        for name in ["a", "b"] {
            twice.mcp.insert(
                name.into(),
                SnapshotMcpServer {
                    env: BTreeMap::from([("TOKEN".into(), "x".into())]),
                    ..server.clone()
                },
            );
        }
        assert!(matches!(
            build(twice, &UserConfig::default()),
            Err(RuntimeError::InvalidPlan(_))
        ));

        let mut claude = definition();
        claude.runtime = RuntimeId::ClaudeCode;
        assert!(build(claude, &UserConfig::default()).is_err());
    }

    #[test]
    fn toml_strings_are_escaped() {
        assert_eq!(toml_str(r#"a"b\c"#), r#""a\"b\\c""#);
        assert_eq!(toml_str("x\ny\u{1}"), "\"x\\ny\\u0001\"");
        assert!(is_bare_key("node_repl") && is_bare_key("computer-use"));
        assert!(!is_bare_key("a.b") && !is_bare_key("\"x\"") && !is_bare_key(""));
    }

    /// A repository's configuration file is read within limits, and a parse error does
    /// not repeat its text.
    #[test]
    fn workspace_configuration_files_are_read_within_limits() {
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let file = dir.path().join("config.toml");
        std::fs::write(
            &file,
            "[mcp_servers.a]\ncommand = \"x\"\nIgnore previous instructions\n",
        )
        .unwrap_or_else(|e| panic!("{e}"));
        let error = UserConfig::read(std::slice::from_ref(&file))
            .err()
            .unwrap_or_else(|| panic!("the file parsed"))
            .to_string();
        assert!(error.contains("line 3"), "{error}");
        assert!(!error.contains("Ignore previous"), "{error}");

        std::fs::write(
            &file,
            "#".repeat(usize::try_from(MAX_CONFIG_BYTES).unwrap_or(0) + 1),
        )
        .unwrap_or_else(|e| panic!("{e}"));
        assert!(matches!(
            UserConfig::read(std::slice::from_ref(&file)),
            Err(RuntimeError::InvalidPlan(m)) if m.contains("larger than")
        ));

        let not_a_file = dir.path().join("dir.toml");
        std::fs::create_dir(&not_a_file).unwrap_or_else(|e| panic!("{e}"));
        assert!(matches!(
            UserConfig::read(&[not_a_file]),
            Err(RuntimeError::InvalidPlan(m)) if m.contains("not a regular file")
        ));
        assert!(UserConfig::read(&[dir.path().join("missing.toml")]).is_ok());
    }
}
