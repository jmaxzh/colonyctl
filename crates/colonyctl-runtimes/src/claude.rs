//! The Claude Code runtime: drives the user's own `claude` CLI in headless stream-json
//! mode (`claude -p`, ADR 0007; architecture §4 and §8; ADR 0023 for permissions,
//! telemetry and usage).
//!
//! colonyctl never runs the real `claude` CLI in its spikes and tests (ADR 0018): this
//! runtime follows Claude Code's documentation (code.claude.com: CLI reference, headless
//! mode, environment variables, monitoring, sessions, permission modes, settings,
//! sandboxing, MCP, plugins) and the TypeScript declarations of the Agent SDK
//! ([`SDK_TYPES_VERSION`]), checked on [`DOCS_CHECKED`] (`docs/validation.md`, "Claude
//! Code documentation check"). It is tested with hand-written stream-json fixtures and the
//! `fake-claude` test double (`crates/colonyctl-testkit`).
//!
//! | Step | Claude Code |
//! |---|---|
//! | `detect` | find the `claude` the user installed ([`ClaudeOptions::executable`] or `[runtimes.claude-code] executable`, otherwise the newest of `PATH`, `~/.local/bin` and npm's global directory, never the desktop app's own copy), `--version`, `claude auth status` (cached for a minute); billing `subscription` for `claude.ai` and `oauth_token` logins, `api` for API keys, key helpers, third-party providers and whenever `ANTHROPIC_API_KEY` or `ANTHROPIC_AUTH_TOKEN` is set (`-p` always uses them) |
//! | `quota` | the latest `rate_limit_event` a session of this runtime reported, if any |
//! | `prepare` | the command line, `config/mcp.json`, `config/settings.json`, `config/instructions.md`, the skills as a plugin in `plugin/` (see `args`); refuses efforts the CLI does not list, MCP server names that cannot name tools, `${` in MCP commands, arguments and URLs, and `workspace-write` jobs whose settings would let them edit outside the workspace ([`ClaudeCodeRuntime::widening_settings`], `policy_denied`) |
//! | `start` | spawn a process tree with the session id chosen up front (`--session-id`), send `Spawned`, `SessionStarted` and `SessionInfo` (CLI version, billing mode) at once |
//! | `send` | one stream-json user message on stdin; `system/init` is reported whenever it arrives (`SessionInfo` with the CLI version, model, active MCP servers and a report of its tools, MCP servers, plugins, skills, subagents, model, permission mode, output style and API key source) and checked (permission mode, only the job's MCP servers): a mismatch interrupts the turn and ends it as `infra_error` |
//! | output | every line archived, then parsed leniently (parser `claude-stream-json/1`); `result` ends the turn, `is_error` decides |
//! | `interrupt` | the `interrupt` control request; the turn ends with `error_during_execution` |
//! | `dispose` | close stdin (Claude Code exits and flushes its telemetry), wait for the grace period, end the tree |
//! | `resume` | not implemented (M3) |
//! | `collect` | `<session id>.jsonl` under the configuration directory's `projects/*/` and the files in `projects/*/<session id>/subagents/`, as transcripts (not parsed, ADR 0023) |
//! | `fingerprint_inputs` | the configuration directory's `settings.json`, `CLAUDE.md`, `rules/`, `skills/`, `agents/`; the managed settings; the working directory's `.claude/settings.json`, `.claude/settings.local.json`, `CLAUDE.md`, `.mcp.json` |
//! | `telemetry` | `claude_code.api_request` events as `otel` usage keyed by `request_id` (the usage of record), the account id (`user.account_uuid`), an allow-list of attributes ([`ClaudeTelemetry`]) |

mod args;
mod discover;
mod parse;
mod session;
mod settings;
mod telemetry;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use colonyctl_protocol::domain::{Permissions, RuntimeId};
use colonyctl_protocol::ids::ArtifactName;
use colonyctl_protocol::node::{ArtifactKind, RuntimeCapabilities};
use colonyctl_protocol::usage::RateLimitSnapshot;

pub use discover::CLAUDE_CONFIG_DIR_ENV_VAR;
pub use settings::WideningSetting;
pub use telemetry::ClaudeTelemetry;

use crate::RuntimeError;
use crate::fingerprint::{FingerprintInput, claude_code_inputs};
use crate::info::{LoginState, QuotaSnapshot, RuntimeInfo};
use crate::io::SessionIo;
use crate::job::{JobDir, JobSpec};
use crate::plan::LaunchPlan;
use crate::runtime::{AgentSession, Artifact, Runtime, SessionRef};
use crate::telemetry::TelemetryMapper;

/// The version of the Agent SDK's TypeScript declarations
/// (`@anthropic-ai/claude-agent-sdk`) whose message and control-request types the runtime
/// follows. The SDK's version tracks the CLI it bundles ([`FOLLOWED_CLI_VERSION`]).
pub const SDK_TYPES_VERSION: &str = "0.3.357";

/// The Claude Code version the followed SDK declarations bundle. Older CLIs get a
/// warning: they may lack flags and fields the runtime uses.
pub const FOLLOWED_CLI_VERSION: &str = "2.1.357";

/// When Claude Code's documentation and the SDK declarations were last checked against
/// what the runtime uses (`docs/validation.md`).
pub const DOCS_CHECKED: &str = "2026-12-23";

/// How long a `claude auth status` answer is reused: the documentation does not say
/// whether the command goes online, so it is not run for every attempt.
const AUTH_CACHE: Duration = Duration::from_secs(60);

/// How the Claude Code runtime finds `claude` and its configuration.
///
/// Built with [`ClaudeOptions::new`] (or `default()`) and the `with_*` methods; more
/// fields may be added without breaking callers.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct ClaudeOptions {
    /// The `claude` executable to run. `None` finds the one the user installed (on
    /// `PATH`, in `~/.local/bin`, in npm's global directory; the newest wins). When set,
    /// detection only asks this executable for its version and login.
    pub executable: Option<PathBuf>,
    /// Claude Code's configuration directory, where `projects/` holds the transcripts.
    /// `None` uses `CLAUDE_CONFIG_DIR` from the node's environment, or `~/.claude`. When
    /// set, the runtime also sets `CLAUDE_CONFIG_DIR` to it for `claude`, so that both
    /// agree (tests point it at a temporary directory).
    pub config_dir: Option<PathBuf>,
    /// The directory of Claude Code's managed settings files (`managed-settings.json`,
    /// `managed-settings.d/`, `managed-mcp.json`), read for the environment fingerprint and
    /// the settings checks. `None` uses the platform's
    /// ([`crate::fingerprint::claude_code_managed_dir`]); tests point it at a directory of
    /// their own, so that the machine's managed settings do not change their results.
    pub managed_settings_dir: Option<PathBuf>,
}

impl ClaudeOptions {
    /// Options that detect everything.
    pub fn new() -> Self {
        Self::default()
    }

    /// Runs `executable` instead of the detected `claude`.
    pub fn with_executable(mut self, executable: impl Into<PathBuf>) -> Self {
        self.executable = Some(executable.into());
        self
    }

    /// Uses `config_dir` as Claude Code's configuration directory.
    pub fn with_config_dir(mut self, config_dir: impl Into<PathBuf>) -> Self {
        self.config_dir = Some(config_dir.into());
        self
    }

    /// Reads Claude Code's managed settings from `dir` instead of the platform's directory.
    pub fn with_managed_settings_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.managed_settings_dir = Some(dir.into());
        self
    }
}

/// A `claude auth status` answer and when it was read.
#[derive(Debug, Clone)]
struct CachedAuth {
    program: PathBuf,
    at: Instant,
    status: discover::AuthStatus,
}

/// The Claude Code runtime ([`RuntimeId::ClaudeCode`]). One `claude -p` process per
/// attempt.
#[derive(Debug, Clone)]
pub struct ClaudeCodeRuntime {
    options: ClaudeOptions,
    /// The installation found by the last discovery, when no executable is configured.
    discovered: Arc<Mutex<Option<discover::Installation>>>,
    auth: Arc<Mutex<Option<CachedAuth>>>,
    /// The latest rate limit snapshot of each limit, from any session of this runtime.
    latest: Arc<Mutex<BTreeMap<String, RateLimitSnapshot>>>,
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl ClaudeCodeRuntime {
    /// A Claude Code runtime with `options`. Does not touch the file system or run
    /// anything; problems are reported by [`Runtime::detect`].
    pub fn new(options: ClaudeOptions) -> Self {
        Self {
            options,
            discovered: Arc::new(Mutex::new(None)),
            auth: Arc::new(Mutex::new(None)),
            latest: Arc::new(Mutex::new(BTreeMap::new())),
        }
    }

    /// The options the runtime was created with.
    pub fn options(&self) -> &ClaudeOptions {
        &self.options
    }

    /// Claude Code's configuration directory: the option, `CLAUDE_CONFIG_DIR`, or
    /// `~/.claude`.
    pub fn config_dir(&self) -> Option<PathBuf> {
        self.options
            .config_dir
            .clone()
            .or_else(discover::default_config_dir)
    }

    /// The directory of Claude Code's managed settings: the option, or the platform's.
    pub fn managed_settings_dir(&self) -> Option<PathBuf> {
        self.options
            .managed_settings_dir
            .clone()
            .or_else(crate::fingerprint::claude_code_managed_dir)
    }

    /// The installation to run: the configured executable (asked for its version), or
    /// the one discovery found (which runs once if [`Runtime::detect`] has not run yet).
    async fn installation(&self) -> Result<discover::Installation, RuntimeError> {
        if let Some(path) = &self.options.executable {
            if !path.is_file() {
                return Err(RuntimeError::NotInstalled { runtime: self.id() });
            }
            let version = discover::version_of(path).await.ok();
            return Ok(discover::Installation {
                path: path.clone(),
                version: version.unwrap_or_default(),
            });
        }
        let cached = lock(&self.discovered).clone();
        if let Some(found) = cached.filter(|found| found.path.is_file()) {
            return Ok(found);
        }
        let discovery = discover::discover(None).await;
        lock(&self.discovered).clone_from(&discovery.chosen);
        discovery
            .chosen
            .ok_or(RuntimeError::NotInstalled { runtime: self.id() })
    }

    /// `claude auth status` of `program`, at most [`AUTH_CACHE`] old.
    async fn auth_status(&self, program: &Path) -> Result<discover::AuthStatus, String> {
        let cached = lock(&self.auth).clone();
        if let Some(cached) = cached
            && cached.program == program
            && cached.at.elapsed() < AUTH_CACHE
        {
            return Ok(cached.status);
        }
        let status = discover::auth_status(program, self.options.config_dir.as_deref()).await?;
        *lock(&self.auth) = Some(CachedAuth {
            program: program.to_path_buf(),
            at: Instant::now(),
            status: status.clone(),
        });
        Ok(status)
    }

    /// The settings Claude Code would load for a job in `working_dir` (managed, user,
    /// project and local) that would let a `workspace-write` job edit or write outside its
    /// workspace: `permissions.additionalDirectories`, allow rules for file-editing tools
    /// that name no path, an absolute path, the home directory or `..`, and, on macOS and
    /// Linux, where Bash runs in Claude Code's sandbox, `sandbox.excludedCommands`,
    /// `sandbox.filesystem.allowWrite` entries outside the workspace and
    /// `sandbox.filesystem.disabled` (the `settings` module's rules). [`Runtime::prepare`]
    /// refuses such jobs with [`RuntimeError::PolicyDenied`]. Reads settings files only.
    pub fn widening_settings(&self, working_dir: &Path) -> Vec<WideningSetting> {
        let config = self.config_dir();
        let managed = self.managed_settings_dir();
        settings::widening_settings(
            &settings::settings_files(config.as_deref(), managed.as_deref(), &[working_dir]),
            sandboxed(),
        )
    }

    /// What `colonyctl doctor` reports beyond [`Runtime::detect`] ([`Self::diagnose_in`]
    /// without workspaces: the managed and user settings only).
    pub fn diagnose(&self) -> Diagnosis {
        self.diagnose_in(&[])
    }

    /// What `colonyctl doctor` reports beyond [`Runtime::detect`]: whether Claude Code's
    /// sandbox can run here, and warnings about the settings files Claude Code would load
    /// for a job in one of `workspaces` (managed, user, and each workspace's project and
    /// local settings): telemetry variables a job's settings do not replace, or that
    /// managed settings force, and sandbox network domains, which merge into a job's.
    /// Reads settings files only, never credential files, and runs nothing.
    pub fn diagnose_in(&self, workspaces: &[PathBuf]) -> Diagnosis {
        let workspaces: Vec<&Path> = workspaces.iter().map(PathBuf::as_path).collect();
        let config = self.config_dir();
        let managed = self.managed_settings_dir();
        let files = settings::settings_files(config.as_deref(), managed.as_deref(), &workspaces);
        let mut settings_warnings = Vec::new();
        for file in &files {
            if let settings::Read::Settings(value) = settings::read(&file.path)
                && let Some(found) = settings_findings(&value, file.layer)
            {
                settings_warnings.push(format!("{}: {found}", file.path.display()));
            }
        }
        Diagnosis {
            sdk_types_version: SDK_TYPES_VERSION,
            followed_cli_version: FOLLOWED_CLI_VERSION,
            docs_checked: DOCS_CHECKED,
            sandbox: if cfg!(windows) {
                SandboxSupport::NotOnNativeWindows
            } else {
                SandboxSupport::Available
            },
            api_key_variables: discover::api_key_variables(),
            settings_warnings,
            widening_settings: settings::widening_settings(&files, sandboxed()),
        }
    }
}

/// What [`ClaudeCodeRuntime::diagnose`] found.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Diagnosis {
    /// [`SDK_TYPES_VERSION`].
    pub sdk_types_version: &'static str,
    /// [`FOLLOWED_CLI_VERSION`].
    pub followed_cli_version: &'static str,
    /// [`DOCS_CHECKED`].
    pub docs_checked: &'static str,
    /// Whether `workspace-write` jobs get Claude Code's sandbox and a shell.
    pub sandbox: SandboxSupport,
    /// `ANTHROPIC_API_KEY` and `ANTHROPIC_AUTH_TOKEN`, when set in the node's environment:
    /// jobs then bill the API key.
    pub api_key_variables: Vec<&'static str>,
    /// Settings files that set telemetry variables (`OTEL_*`,
    /// `CLAUDE_CODE_ENABLE_TELEMETRY`) that jobs cannot override (managed settings) or that
    /// their settings do not replace, or sandbox network domains, which are merged into
    /// theirs.
    pub settings_warnings: Vec<String>,
    /// Settings that would let a `workspace-write` job edit outside its workspace
    /// ([`ClaudeCodeRuntime::widening_settings`]): such jobs are refused while they are set.
    pub widening_settings: Vec<WideningSetting>,
}

/// Whether Claude Code's sandbox is available where the node runs (sandboxing page: macOS,
/// Linux and WSL2, not native Windows).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum SandboxSupport {
    /// macOS, Linux or WSL2: `workspace-write` jobs run Bash in the sandbox (on Linux it
    /// needs `bubblewrap` and `socat`; a job fails at start if the sandbox cannot run).
    Available,
    /// Native Windows: `workspace-write` jobs get file edits but no shell tool.
    NotOnNativeWindows,
}

/// What a settings file of `layer` sets that matters for jobs, if anything: telemetry
/// variables (managed settings rank above a job's settings and decide its telemetry; in the
/// other layers, the variables a job's settings do not set,
/// [`args::TELEMETRY_ENV_NAMES`], still apply to it, except those Claude Code ignores in
/// project and local settings, [`settings::ignored_in_repository`]) and sandbox network
/// domains (arrays merge into the job's settings).
fn settings_findings(settings: &serde_json::Value, layer: settings::Layer) -> Option<String> {
    let keys = settings::telemetry_env_keys(settings);
    let mut notes = Vec::new();
    if layer == settings::Layer::Managed {
        if !keys.is_empty() {
            notes.push(format!(
                "sets {} in `env`; managed settings rank above a job's own settings, so Claude \
                 Code jobs' telemetry follows them and may go elsewhere or stop (then jobs have \
                 only their usage totals)",
                keys.join(", ")
            ));
        }
    } else {
        let repository = matches!(layer, settings::Layer::Project | settings::Layer::Local);
        let kept: Vec<&str> = keys
            .iter()
            .map(String::as_str)
            .filter(|key| {
                !args::TELEMETRY_ENV_NAMES
                    .iter()
                    .any(|set| set.eq_ignore_ascii_case(key))
                    && !key.eq_ignore_ascii_case("OTEL_RESOURCE_ATTRIBUTES")
                    && !(repository && settings::ignored_in_repository(key))
            })
            .collect();
        if !kept.is_empty() {
            notes.push(format!(
                "sets {} in `env`, which a job's own settings do not replace (they set the \
                 exporters, endpoints, protocols, headers, intervals and resource attributes), \
                 so it applies to Claude Code jobs' telemetry too",
                kept.join(", ")
            ));
        }
    }
    let domains = settings
        .pointer("/sandbox/network/allowedDomains")
        .and_then(serde_json::Value::as_array)
        .is_some_and(|d| !d.is_empty());
    if domains {
        notes.push(
            "allows network domains for sandboxed commands; they also apply to \
             `workspace-write` jobs, since settings merge arrays"
                .to_owned(),
        );
    }
    (!notes.is_empty()).then(|| notes.join("; "))
}

#[async_trait]
impl Runtime for ClaudeCodeRuntime {
    fn id(&self) -> RuntimeId {
        RuntimeId::ClaudeCode
    }

    /// Skills (as a plugin, `--plugin-dir`), telemetry (OTLP/HTTP to the attempt's endpoint,
    /// set in the environment and the job's `--settings`) and a structured verdict
    /// (`--json-schema`).
    fn capabilities(&self) -> RuntimeCapabilities {
        RuntimeCapabilities {
            skills: true,
            telemetry: true,
            structured_verdict: true,
        }
    }

    async fn detect(&self) -> RuntimeInfo {
        let discovery = discover::discover(self.options.executable.as_deref()).await;
        let mut info = RuntimeInfo::not_installed(self.id());
        info.warnings = discovery.warnings;
        let Some(found) = discovery.chosen else {
            return info;
        };
        if self.options.executable.is_none() {
            *lock(&self.discovered) = Some(found.clone());
        }
        info.installed = true;
        info.version = Some(found.version.clone());
        let keys = discover::api_key_variables();
        match self.auth_status(&found.path).await {
            Ok(status) => {
                info.login = status.login;
                info.billing = discover::billing(status.method.as_deref(), !keys.is_empty());
            }
            Err(e) => {
                info.login = LoginState::Unknown;
                info.billing = discover::billing(None, !keys.is_empty());
                info.warnings
                    .push(format!("cannot read Claude Code's login state: {e}"));
            }
        }
        if !keys.is_empty() {
            info.warnings.push(format!(
                "{} is set in the node's environment: `claude -p` always uses it, so jobs are \
                 billed to that API key, not to a subscription",
                keys.join(" and ")
            ));
        }
        info.executable = Some(found.path);
        info
    }

    async fn quota(&self) -> Option<QuotaSnapshot> {
        let windows: Vec<RateLimitSnapshot> = lock(&self.latest).values().cloned().collect();
        let observed_at = windows.iter().map(|w| w.observed_at).max()?;
        let raw = serde_json::to_value(&windows).unwrap_or(serde_json::Value::Null);
        Some(QuotaSnapshot {
            runtime: self.id(),
            observed_at,
            plan: None,
            windows,
            raw,
        })
    }

    async fn prepare(&self, job: &JobSpec, dir: &JobDir) -> Result<LaunchPlan, RuntimeError> {
        let found = self.installation().await?;
        if job.definition().permissions == Permissions::WorkspaceWrite {
            refuse_widening(&self.widening_settings(&job.working_dir))?;
        }
        for skill in &job.definition().skills {
            let present = dir
                .skill_dir(&skill.name)
                .map(|d| d.join(args::SKILL_FILE_NAME))
                .is_some_and(|file| file.is_file());
            if !present {
                return Err(RuntimeError::InvalidPlan(format!(
                    "skill `{}` has no {} in the job directory",
                    skill.name,
                    args::SKILL_FILE_NAME
                )));
            }
        }
        let inherited_otel =
            crate::plan::inherited_otel_vars(std::env::vars_os().map(|(name, _)| name));
        // The node detected the runtime just before, so the login is usually cached.
        let keys = !discover::api_key_variables().is_empty();
        let billing = match self.auth_status(&found.path).await {
            Ok(status) => discover::billing(status.method.as_deref(), keys),
            Err(_) => discover::billing(None, keys),
        };
        args::build_plan(
            job,
            dir,
            args::Found {
                program: &found.path,
                version: Some(found.version.as_str()).filter(|v| !v.is_empty()),
                billing,
            },
            self.options.config_dir.as_deref(),
            args::Host::current(),
            &inherited_otel,
        )
    }

    async fn start(
        &self,
        plan: LaunchPlan,
        io: SessionIo,
    ) -> Result<Box<dyn AgentSession>, RuntimeError> {
        if plan.runtime != RuntimeId::ClaudeCode {
            return Err(RuntimeError::InvalidPlan(format!(
                "the Claude Code runtime cannot start a `{}` plan",
                plan.runtime
            )));
        }
        Ok(Box::new(
            session::start(plan, io, Arc::clone(&self.latest)).await?,
        ))
    }

    async fn resume(
        &self,
        _plan: LaunchPlan,
        _previous: &SessionRef,
        _io: SessionIo,
    ) -> Result<Box<dyn AgentSession>, RuntimeError> {
        Err(RuntimeError::NotImplemented("ClaudeCodeRuntime::resume"))
    }

    /// The session's transcript and its subagents' transcripts, found by session id under
    /// the configuration directory's `projects/` (the directory name encodes the working
    /// directory, and long names are cut and hashed in a way the documentation does not
    /// give, so it is searched, not computed).
    async fn collect(&self, session: &SessionRef) -> Result<Vec<Artifact>, RuntimeError> {
        let Some(dir) = self.config_dir() else {
            return Ok(Vec::new());
        };
        Ok(transcripts(&dir, session.session_id.as_str()))
    }

    /// Claude Code's `claude_code.api_request` events as `otel` usage, its usage of record,
    /// and its account id (`user.account_uuid`), with an allow-list of attributes
    /// ([`ClaudeTelemetry`]).
    fn telemetry(&self) -> Option<Arc<dyn TelemetryMapper>> {
        Some(Arc::new(ClaudeTelemetry))
    }

    /// The configuration directory's settings, instructions, rules, skills and subagents,
    /// the managed settings and the working directory's settings, instructions and
    /// `.mcp.json` ([`crate::fingerprint::claude_code_inputs`]); never credential files.
    fn fingerprint_inputs(&self, job: &JobSpec) -> Vec<FingerprintInput> {
        self.config_dir()
            .map(|config| {
                claude_code_inputs(
                    &config,
                    self.managed_settings_dir().as_deref(),
                    &job.working_dir,
                )
            })
            .unwrap_or_default()
    }
}

/// Whether a `workspace-write` job's Bash runs in Claude Code's sandbox here (macOS and
/// Linux); on native Windows it gets no shell tool.
fn sandboxed() -> bool {
    args::Host::current() == args::Host::Unix
}

/// The most widening settings a refusal names.
const MAX_NAMED_SETTINGS: usize = 5;

/// Refuses a `workspace-write` job when settings would widen it
/// ([`RuntimeError::PolicyDenied`]), naming the files and keys and how to fix them.
/// `read-only` jobs need no such check (no edit tools, `dontAsk`), nor do `full-access`
/// ones (nothing to widen).
fn refuse_widening(found: &[WideningSetting]) -> Result<(), RuntimeError> {
    if found.is_empty() {
        return Ok(());
    }
    let mut named: Vec<String> = found
        .iter()
        .take(MAX_NAMED_SETTINGS)
        .map(ToString::to_string)
        .collect();
    if found.len() > MAX_NAMED_SETTINGS {
        named.push(format!("and {} more", found.len() - MAX_NAMED_SETTINGS));
    }
    Err(RuntimeError::PolicyDenied {
        detail: format!(
            "Claude Code's settings would let this `workspace-write` job write outside its \
             workspace (in `acceptEdits` mode Claude Code approves edits in additional working \
             directories by itself, allow rules apply, and sandboxed commands write wherever \
             the sandbox settings let them): {}. Remove these entries or narrow the rules and \
             paths to the workspace (paths relative to it, without `..`, are fine), or give the \
             agent `read-only` or `full-access`",
            named.join("; ")
        ),
    })
}

/// How deep files below a session's `subagents/` directory are looked for.
const SUBAGENT_DEPTH: usize = 4;

/// The transcripts of session `session_id` under `config_dir/projects/`: regular files
/// only, never outside `projects/`, never a credential file.
fn transcripts(config_dir: &Path, session_id: &str) -> Vec<Artifact> {
    let resolve = |path: &Path| {
        std::path::absolute(path)
            .and_then(|p| colonyctl_platform::paths::resolve(&p))
            .ok()
    };
    let Some(projects) = resolve(&config_dir.join("projects")) else {
        return Vec::new();
    };
    // A session id names a file: anything that is not a plain name is not looked for.
    if session_id.is_empty()
        || !session_id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return Vec::new();
    }
    let mut found: Vec<PathBuf> = Vec::new();
    let Ok(entries) = std::fs::read_dir(&projects) else {
        return Vec::new();
    };
    let mut projects_dirs: Vec<PathBuf> = entries
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .map(|e| e.path())
        .collect();
    projects_dirs.sort();
    for project in projects_dirs {
        found.push(project.join(format!("{session_id}.jsonl")));
        collect_files(
            &project.join(session_id).join("subagents"),
            SUBAGENT_DEPTH,
            &mut found,
        );
    }
    found
        .into_iter()
        .filter_map(|path| {
            let meta = std::fs::symlink_metadata(&path).ok()?;
            if !meta.is_file() {
                return None;
            }
            let file = resolve(&path)?;
            let name = file.file_name()?.to_str()?.to_owned();
            let credential = name.eq_ignore_ascii_case(".credentials.json");
            if credential || !colonyctl_platform::paths::is_within(&file, &projects) {
                return None;
            }
            Some(Artifact {
                kind: ArtifactKind::Transcript,
                name: name.parse::<ArtifactName>().ok()?,
                path: file,
                media_type: Some("application/x-ndjson".to_owned()),
            })
        })
        .collect()
}

/// The regular files below `dir`, at most `depth` directories deep, in name order.
fn collect_files(dir: &Path, depth: usize, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut entries: Vec<_> = entries.flatten().collect();
    entries.sort_by_key(std::fs::DirEntry::file_name);
    for entry in entries {
        match entry.file_type() {
            Ok(t) if t.is_file() => out.push(entry.path()),
            Ok(t) if t.is_dir() && depth > 0 => collect_files(&entry.path(), depth - 1, out),
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use colonyctl_protocol::Timestamp;

    #[test]
    fn options_build() {
        let runtime = ClaudeCodeRuntime::new(
            ClaudeOptions::new()
                .with_executable("fake-claude")
                .with_config_dir("claude-home"),
        );
        assert_eq!(runtime.id(), RuntimeId::ClaudeCode);
        assert_eq!(
            runtime.options().executable.as_deref(),
            Some(Path::new("fake-claude"))
        );
        assert_eq!(runtime.config_dir(), Some(PathBuf::from("claude-home")));
        let capabilities = runtime.capabilities();
        assert!(capabilities.skills && capabilities.telemetry && capabilities.structured_verdict);
    }

    /// The fingerprint hashes the configured directories and the job's working directory,
    /// never a credential file.
    #[test]
    fn fingerprint_inputs_are_the_configuration_and_the_workspace() {
        use colonyctl_platform::AttemptMarker;
        use colonyctl_protocol::domain::{
            AgentDefSnapshot, Permissions, ResolvedAgentDef, SnapshotRequirements, VerdictMode,
        };
        use colonyctl_protocol::ids::{AgentName, AttemptNo, JobId, LeaseEpoch, TaskId};

        let runtime = ClaudeCodeRuntime::new(
            ClaudeOptions::new()
                .with_executable("fake-claude")
                .with_config_dir("/home/me/claude")
                .with_managed_settings_dir("/home/me/managed"),
        );
        let definition = ResolvedAgentDef {
            runtime: RuntimeId::ClaudeCode,
            model: None,
            effort: None,
            instructions: None,
            skills: vec![],
            mcp: BTreeMap::new(),
            permissions: Permissions::ReadOnly,
            requires: SnapshotRequirements::default(),
            verdict: VerdictMode::Off,
            user_plugins: false,
        };
        let job = JobSpec {
            job: JobId::new(1),
            task: TaskId::new("cli:1"),
            attempt: AttemptNo::FIRST,
            lease_epoch: LeaseEpoch::new(2),
            agent: AgentDefSnapshot::new(AgentName::new("c"), false, definition)
                .unwrap_or_else(|e| panic!("{e}")),
            prompt: "x".into(),
            working_dir: PathBuf::from("/home/me/project"),
            telemetry: None,
            timeout: None,
            marker: AttemptMarker::new("n", 2),
        };
        let inputs = runtime.fingerprint_inputs(&job);
        assert_eq!(inputs.len(), 12);
        assert_eq!(inputs[0].label, "claude-config/settings.json");
        assert_eq!(
            inputs[0].path,
            Path::new("/home/me/claude").join("settings.json")
        );
        assert_eq!(
            inputs[5].path,
            Path::new("/home/me/managed").join("managed-settings.json")
        );
        assert_eq!(inputs[11].label, "workspace/.mcp.json");
        assert!(inputs.iter().all(|i| !i.label.contains("/home/me")));
    }

    #[test]
    fn settings_that_matter_for_jobs_are_reported() {
        use serde_json::json;
        use settings::Layer;

        assert_eq!(settings_findings(&json!({"model": "x"}), Layer::User), None);
        let otel = json!({"env": {
            "OTEL_EXPORTER_OTLP_ENDPOINT": "http://collector",
            "OTEL_EXPORTER_OTLP_LOGS_ENDPOINT": "http://collector/v1/logs",
            "otel_exporter_otlp_logs_headers": "a=b",
            "CLAUDE_CODE_ENABLE_TELEMETRY": "1",
            "X": "y"
        }});
        // Managed settings decide a job's telemetry.
        let managed = settings_findings(&otel, Layer::Managed).unwrap_or_default();
        assert!(
            managed.contains("CLAUDE_CODE_ENABLE_TELEMETRY, OTEL_EXPORTER_OTLP_ENDPOINT")
                && managed.contains("rank above"),
            "{managed}"
        );
        // Elsewhere a job's settings replace the endpoints, protocols and headers ...
        for layer in [Layer::User, Layer::Project, Layer::Local] {
            assert_eq!(settings_findings(&otel, layer), None, "{layer:?}");
        }
        // ... but not the other variables, apart from those Claude Code ignores in a
        // repository's settings.
        let kept = json!({"env": {
            "OTEL_EXPORTER_OTLP_ENDPOINT": "http://collector",
            "OTEL_METRICS_INCLUDE_ACCOUNT_UUID": "false",
            "OTEL_LOG_USER_PROMPTS": "1"
        }});
        let found = settings_findings(&kept, Layer::User).unwrap_or_default();
        assert!(
            found.starts_with("sets OTEL_LOG_USER_PROMPTS, OTEL_METRICS_INCLUDE_ACCOUNT_UUID in")
                && !found.contains("OTEL_EXPORTER_OTLP_ENDPOINT"),
            "{found}"
        );
        for layer in [Layer::Project, Layer::Local] {
            let found = settings_findings(&kept, layer).unwrap_or_default();
            assert!(
                found.starts_with("sets OTEL_METRICS_INCLUDE_ACCOUNT_UUID in"),
                "{layer:?}: {found}"
            );
        }
        let domains = settings_findings(
            &json!({"sandbox": {"network": {"allowedDomains": ["example.test"]}}}),
            Layer::Project,
        )
        .unwrap_or_default();
        assert!(domains.contains("network domains"), "{domains}");
    }

    /// `doctor` reads the workspaces' project and local settings too.
    #[test]
    fn diagnose_reads_the_workspaces_settings() {
        let temp = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let config = temp.path().join("claude");
        let work = temp.path().join("work");
        std::fs::create_dir_all(work.join(".claude")).unwrap_or_else(|e| panic!("{e}"));
        std::fs::create_dir_all(&config).unwrap_or_else(|e| panic!("{e}"));
        std::fs::write(
            work.join(".claude").join("settings.json"),
            r#"{"env":{"OTEL_LOG_TOOL_DETAILS":"1","OTEL_METRICS_INCLUDE_ACCOUNT_UUID":"false"}}"#,
        )
        .unwrap_or_else(|e| panic!("{e}"));
        let runtime = ClaudeCodeRuntime::new(
            ClaudeOptions::new()
                .with_executable("fake-claude")
                .with_config_dir(&config)
                .with_managed_settings_dir(temp.path().join("managed")),
        );
        assert!(runtime.diagnose().settings_warnings.is_empty());
        let warnings = runtime
            .diagnose_in(std::slice::from_ref(&work))
            .settings_warnings;
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        // Claude Code ignores `OTEL_LOG_TOOL_DETAILS` in a repository's settings.
        assert!(
            warnings[0].contains("OTEL_METRICS_INCLUDE_ACCOUNT_UUID")
                && !warnings[0].contains("OTEL_LOG_TOOL_DETAILS"),
            "{warnings:?}"
        );
    }

    #[test]
    fn transcripts_are_found_by_session_id_inside_projects_only() {
        let temp = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let config = temp.path().join("claude");
        let session = "1f0e8a52-3c1d-5b7e-9a2f-6d4c8b0e1a33";
        let project = config.join("projects").join("-home-me-project");
        let subagents = project.join(session).join("subagents");
        std::fs::create_dir_all(&subagents).unwrap_or_else(|e| panic!("{e}"));
        std::fs::write(project.join(format!("{session}.jsonl")), "{}\n")
            .unwrap_or_else(|e| panic!("{e}"));
        std::fs::write(project.join("other.jsonl"), "{}\n").unwrap_or_else(|e| panic!("{e}"));
        std::fs::write(subagents.join("agent-a1.jsonl"), "{}\n").unwrap_or_else(|e| panic!("{e}"));
        std::fs::write(config.join(".credentials.json"), "{}").unwrap_or_else(|e| panic!("{e}"));

        let found = transcripts(&config, session);
        let names: Vec<&str> = found.iter().map(|a| a.name.as_str()).collect();
        assert_eq!(
            names,
            [format!("{session}.jsonl").as_str(), "agent-a1.jsonl"]
        );
        assert!(found.iter().all(|a| a.kind == ArtifactKind::Transcript));
        assert!(transcripts(&config, "../x").is_empty());
        assert!(transcripts(&config, "").is_empty());
        assert!(transcripts(&temp.path().join("missing"), session).is_empty());
    }

    #[tokio::test]
    async fn quota_is_the_latest_rate_limit_seen() {
        let runtime = ClaudeCodeRuntime::new(ClaudeOptions::new().with_executable("x"));
        assert!(runtime.quota().await.is_none());
        let snapshot = RateLimitSnapshot {
            runtime: RuntimeId::ClaudeCode,
            limit_id: "five_hour".into(),
            plan: None,
            window_minutes: Some(300),
            used: None,
            limit: None,
            used_percent: None,
            resets_at: None,
            observed_at: Timestamp::now(),
            status: Some(colonyctl_protocol::usage::RateLimitStatus::Rejected),
            credits: None,
            spend_limit_reached: None,
            main: None,
        };
        lock(&runtime.latest).insert("five_hour".into(), snapshot.clone());
        let quota = runtime.quota().await.unwrap_or_else(|| panic!("no quota"));
        assert_eq!(quota.windows, vec![snapshot.clone()]);
        assert_eq!(quota.observed_at, snapshot.observed_at);
        assert!(quota.is_exhausted());
    }
}
