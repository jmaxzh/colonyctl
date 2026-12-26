//! The Codex runtime: drives `codex app-server` over JSON-RPC on stdio (architecture §4
//! and §8; the table in the crate documentation shows how it maps onto [`Runtime`]).
//!
//! - Discovery finds the Codex the user actually runs (on Windows inside the Codex app
//!   package, on macOS bundled with the desktop apps, otherwise on `PATH`); the newest
//!   wins and duplicates are reported. [`CodexOptions::executable`] (or
//!   `[runtimes.codex] executable` in `node.toml`, through [`crate::default_registry`])
//!   overrides it.
//! - [`Runtime::prepare`] builds the command line validated in spike S1: per-job MCP
//!   servers, every other configured MCP server switched off, apps, plugins and analytics
//!   off, the MCP servers' variables hidden from the agent's commands, and the log and
//!   metric exporters sent to the job's telemetry endpoint (off without one).
//! - Outside an interactive desktop session (Windows session 0, for example over SSH)
//!   Codex's sandboxed commands time out (spike S1): [`Runtime::detect`] warns, and
//!   [`Runtime::prepare`] refuses `read-only` and `workspace-write` jobs, before anything
//!   starts, with [`RuntimeError::Unavailable`]. `full-access` jobs run without the
//!   sandbox. [`CodexOptions::interactive_session`] replaces the operating system's answer
//!   in tests.
//! - [`Runtime::start`] spawns Codex as a process tree, initializes it, starts a thread
//!   (its id is the session id) and refuses to run when an MCP server other than the
//!   job's own is active.
//! - Every line in both directions goes to the raw archive; notifications become steps
//!   leniently (parser `codex-app-server/1`); server requests are answered at once from
//!   the [`crate::ApprovalPolicy`].
//!
//! `resume` (M3) is not implemented yet.
//!
//! Tests point [`CodexOptions::executable`] at the `fake-codex` test double
//! (`crates/qarig-testkit`) and [`CodexOptions::codex_home`] at a temporary
//! directory; no test runs the real Codex CLI.

mod args;
mod discover;
mod parse;
mod rollout;
mod rpc;
mod session;
mod telemetry;

pub use rollout::{TOKEN_USAGE_RECORD, USAGE_OBJECTS, codex_token_counts, rollout_usage};
pub use telemetry::CodexTelemetry;

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use qarig_protocol::Timestamp;
use qarig_protocol::domain::{
    Effort, ModelInfo, Permissions, RuntimeId, model_name_problem, newest_sol,
};
use qarig_protocol::ids::ArtifactName;
use qarig_protocol::node::{ArtifactKind, RuntimeCapabilities};
use serde_json::{Value, json};

use crate::RuntimeError;
use crate::fingerprint::{FingerprintInput, InputFormat};
use crate::info::{BillingMode, LoginState, QuotaSnapshot, RuntimeInfo};
use crate::io::SessionIo;
use crate::job::{JobDir, JobSpec};
use crate::plan::LaunchPlan;
use crate::runtime::{AgentSession, Artifact, Runtime, SessionRef, TranscriptUsage};
use crate::telemetry::TelemetryMapper;

/// The environment variable that names Codex's configuration directory (default
/// `~/.codex`).
pub const CODEX_HOME_ENV_VAR: &str = "CODEX_HOME";

/// How the Codex runtime finds Codex and its configuration.
///
/// Built with [`CodexOptions::new`] (or `default()`) and the `with_*` methods; more
/// fields may be added without breaking callers.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct CodexOptions {
    /// The Codex executable to run. `None` detects the Codex the user actually runs (on
    /// Windows inside the Codex app package, on macOS bundled with the app, otherwise on
    /// `PATH`; architecture §8). When set, detection only asks this executable for its
    /// version and login.
    pub executable: Option<PathBuf>,
    /// The Codex configuration directory whose `config.toml` the runtime reads (to turn
    /// off the user's global MCP servers per job, architecture §4) and whose `sessions/`
    /// holds the rollout transcripts. `None` uses `CODEX_HOME` from the node's environment,
    /// or `~/.codex`. When set, the runtime also sets `CODEX_HOME` to it in the agent's
    /// environment, so that Codex and the runtime agree.
    pub codex_home: Option<PathBuf>,
    /// Whether this process runs in an interactive desktop session. `None` asks the
    /// operating system ([`qarig_platform::interactive_session`]); tests set it, for
    /// example to `false` to act as a node in Windows session 0, where Codex's sandboxed
    /// commands time out and jobs that need the sandbox are refused.
    pub interactive_session: Option<bool>,
}

impl CodexOptions {
    /// Options that detect everything.
    pub fn new() -> Self {
        Self::default()
    }

    /// Answers whether this process runs in an interactive desktop session instead of
    /// asking the operating system.
    pub fn with_interactive_session(mut self, interactive: bool) -> Self {
        self.interactive_session = Some(interactive);
        self
    }

    /// Runs `executable` instead of the detected Codex.
    pub fn with_executable(mut self, executable: impl Into<PathBuf>) -> Self {
        self.executable = Some(executable.into());
        self
    }

    /// Uses `codex_home` as Codex's configuration directory.
    pub fn with_codex_home(mut self, codex_home: impl Into<PathBuf>) -> Self {
        self.codex_home = Some(codex_home.into());
        self
    }
}

/// The Codex runtime ([`RuntimeId::Codex`]). One `codex app-server` process per attempt.
#[derive(Debug, Clone)]
pub struct CodexRuntime {
    options: CodexOptions,
    /// The executable found by the last discovery, when no override is set.
    discovered: Arc<Mutex<Option<PathBuf>>>,
    /// The models Codex listed last, for when it cannot list them.
    models: Arc<Mutex<Vec<ModelInfo>>>,
}

impl CodexRuntime {
    /// A Codex runtime with `options`. Does not touch the file system; problems are
    /// reported by [`Runtime::detect`].
    pub fn new(options: CodexOptions) -> Self {
        Self {
            options,
            discovered: Arc::new(Mutex::new(None)),
            models: Arc::default(),
        }
    }

    /// The options the runtime was created with.
    pub fn options(&self) -> &CodexOptions {
        &self.options
    }

    /// The executable override, if any.
    pub fn executable(&self) -> Option<&Path> {
        self.options.executable.as_deref()
    }

    /// Whether this process runs in an interactive desktop session: the option, or the
    /// operating system's answer (`None` when it cannot be told).
    fn interactive_session(&self) -> Option<bool> {
        self.options
            .interactive_session
            .or_else(qarig_platform::interactive_session)
    }

    /// Codex's configuration directory: the option, `CODEX_HOME`, or `~/.codex`.
    fn codex_home(&self) -> Option<PathBuf> {
        self.options
            .codex_home
            .clone()
            .or_else(discover::default_codex_home)
    }

    /// The executable to run: the override, or the one found by discovery (which runs
    /// once if [`Runtime::detect`] has not run yet).
    async fn program(&self) -> Result<PathBuf, RuntimeError> {
        if let Some(path) = &self.options.executable {
            return if path.is_file() {
                Ok(path.clone())
            } else {
                Err(RuntimeError::NotInstalled { runtime: self.id() })
            };
        }
        let cached = self
            .discovered
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        if let Some(path) = cached.filter(|p| p.is_file()) {
            return Ok(path);
        }
        let discovery = discover::discover(None).await;
        let path = discovery.chosen.map(|found| found.path);
        self.discovered
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone_from(&path);
        path.ok_or(RuntimeError::NotInstalled { runtime: self.id() })
    }

    /// The user's configuration as this job's Codex will see it: `config/read` from the
    /// job's working directory returns every layer Codex loads (user, system, managed,
    /// the trusted project's `.codex/` directories between the working directory and the
    /// project root) merged. A Codex without `config/read` falls back to the two files
    /// qarig can name itself; the isolation check after start stays the backstop.
    async fn user_config(
        &self,
        program: &Path,
        job: &JobSpec,
    ) -> Result<args::UserConfig, RuntimeError> {
        let cwd = qarig_platform::paths::plain(&job.working_dir);
        let mut requests = vec![(
            "config/read",
            json!({ "cwd": cwd, "includeLayers": false }),
            session::PROBE_TIMEOUT,
        )];
        // Asked for every job, so that the newest model is the newest when the job starts.
        let choose = job.definition().model.is_none();
        if choose {
            requests.push((MODEL_LIST, model_list_params(), session::EXTRA_TIMEOUT));
        }
        let mut answers = session::app_server_calls(
            program,
            self.options.codex_home.as_deref(),
            Self::probe_args(),
            requests,
        )
        .await
        .unwrap_or_default()
        .into_iter();
        let config = answers.next();
        let models = self.note_models(answers.next());
        let mut user = self.config_of(config, job)?;
        if choose && !user.own_provider {
            user.automatic_model = newest_sol(&models).map(|model| model.id.clone());
        }
        Ok(user)
    }

    /// What `config/read` answered, or what the configuration files say.
    fn config_of(
        &self,
        answer: Option<Result<Value, RuntimeError>>,
        job: &JobSpec,
    ) -> Result<args::UserConfig, RuntimeError> {
        match answer {
            Some(Ok(answer)) if answer["config"].is_object() => {
                Ok(args::UserConfig::from_effective(&answer["config"]))
            }
            _ => {
                let mut files = vec![job.working_dir.join(".codex").join(args::CONFIG_FILE_NAME)];
                if let Some(home) = self.codex_home() {
                    files.insert(0, home.join(args::CONFIG_FILE_NAME));
                }
                args::UserConfig::read(&files)
            }
        }
    }

    /// The models in an answer to `model/list`; without a usable one, those listed last.
    fn note_models(&self, answer: Option<Result<Value, RuntimeError>>) -> Vec<ModelInfo> {
        let mut known = self.models.lock().unwrap_or_else(PoisonError::into_inner);
        // Not from a Codex that is too old for it, or one that is offline.
        if let Some(Ok(answer)) = answer {
            let listed = listed_models(&answer);
            if !listed.is_empty() {
                *known = listed;
            }
        }
        known.clone()
    }

    /// The arguments of a short-lived app-server for `detect`, `prepare` and `quota`.
    fn probe_args() -> Vec<String> {
        let mut args = args::isolation_args();
        args.push(args::APP_SERVER.to_owned());
        args
    }
}

/// The warning `detect` reports outside an interactive session (Windows session 0), where
/// Codex's sandboxed commands time out (spike S1).
const SESSION_0_WARNING: &str = "not running in the desktop session (Windows session 0, \
     for example over SSH or as a service): Codex's sandboxed commands time out there, so \
     jobs with `read-only` or `workspace-write` permissions are refused; start qarig in \
     the desktop session";

/// Why a job with `permissions` cannot run when `interactive` says this process is not in
/// an interactive session (Windows session 0), or `None` when it can. `read-only` and
/// `workspace-write` run in Codex's sandbox, whose commands time out there (spike S1);
/// `full-access` runs without it ([`args::sandbox_mode`]). Nothing is refused when the
/// session cannot be told.
///
/// The detail names only the desktop session as the way out. `full-access` is not offered
/// as one: a node allows it only when its `max_permissions` says so, which `qarig
/// init` does not write, and it is advised against on the hub's machine, where agents can
/// read the API token (architecture §10).
fn sandbox_refusal(interactive: Option<bool>, permissions: Permissions) -> Option<RuntimeError> {
    let name = match permissions {
        Permissions::ReadOnly => "read-only",
        Permissions::WorkspaceWrite => "workspace-write",
        Permissions::FullAccess => return None,
    };
    (interactive == Some(false)).then(|| RuntimeError::Unavailable {
        runtime: RuntimeId::Codex,
        detail: format!(
            "`{name}` permissions need Codex's sandbox, and the node runs in Windows session 0 \
             (for example started over SSH or as a service), where sandboxed commands time \
             out; start the node in the desktop session"
        ),
    })
}

/// The request that lists the models an account can use.
const MODEL_LIST: &str = "model/list";

/// All of them at once: there are about a dozen.
fn model_list_params() -> Value {
    json!({ "limit": 200, "includeHidden": false })
}

/// The models in a `model/list` answer that are not hidden.
fn listed_models(answer: &Value) -> Vec<ModelInfo> {
    let effort = |value: &Value| {
        value
            .as_str()
            .filter(|e| !e.is_empty())
            .map(|e| Effort::new(e.to_owned()))
    };
    answer["data"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|model| model["hidden"].as_bool() != Some(true))
        .filter_map(|model| {
            let id = model["model"].as_str().or_else(|| model["id"].as_str())?;
            model_name_problem(id).is_none().then(|| ModelInfo {
                id: id.to_owned(),
                efforts: model["supportedReasoningEfforts"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|e| effort(&e["reasoningEffort"]))
                    .collect(),
                default_effort: effort(&model["defaultReasoningEffort"]),
            })
        })
        .collect()
}

/// Login state and billing from an `account/read` answer. The account's e-mail address
/// is not looked at.
fn account_state(answer: &Value) -> (LoginState, BillingMode) {
    match answer["account"]["type"].as_str() {
        Some("chatgpt") => (LoginState::LoggedIn, BillingMode::Subscription),
        Some("apiKey") => (LoginState::LoggedIn, BillingMode::Api),
        Some(_) => (LoginState::LoggedIn, BillingMode::Unknown),
        None if answer["requiresOpenaiAuth"].as_bool() == Some(true) => {
            (LoginState::LoggedOut, BillingMode::Unknown)
        }
        None => (LoginState::Unknown, BillingMode::Unknown),
    }
}

/// A quota snapshot from an `account/rateLimits/read` answer. `rateLimits` is the account's
/// main limit, unless `rateLimitsByLimitId` has it apart from the one shown there.
fn quota_snapshot(answer: Value) -> Option<QuotaSnapshot> {
    let observed_at = Timestamp::now();
    let first = answer.get("rateLimits")?;
    let first_id = first["limitId"].as_str().map(str::to_owned);
    let others = answer["rateLimitsByLimitId"].as_object();
    let first_is_main = parse::is_main_limit(first)
        || !others.is_some_and(|others| others.values().any(parse::is_main_limit));
    let (plan, mut windows) = parse::rate_limit_windows(first, first_is_main, observed_at).ok()?;
    if let Some(others) = others {
        for (id, snapshot) in others {
            // Without a `limitId` in `rateLimits`, that is the main one.
            let same = first_id.as_ref().map_or(id == "codex", |first| first == id);
            let main = !first_is_main && parse::is_main_limit(snapshot);
            if !same && let Ok((_, more)) = parse::rate_limit_windows(snapshot, main, observed_at) {
                windows.extend(more);
            }
        }
    }
    Some(QuotaSnapshot {
        runtime: RuntimeId::Codex,
        observed_at,
        plan,
        windows,
        raw: answer,
    })
}

#[async_trait]
impl Runtime for CodexRuntime {
    fn id(&self) -> RuntimeId {
        RuntimeId::Codex
    }

    /// Skills (`skills/extraRoots/set` and `skill` input items, spike S1) and a
    /// structured verdict (`outputSchema`). No telemetry receiver yet.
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
            *self
                .discovered
                .lock()
                .unwrap_or_else(PoisonError::into_inner) = Some(found.path.clone());
        }
        info.installed = true;
        info.version = Some(found.version);
        if self.interactive_session() == Some(false) {
            info.warnings.push(SESSION_0_WARNING.to_owned());
        }
        let cwd = std::env::temp_dir();
        let answers = session::app_server_calls(
            &found.path,
            self.options.codex_home.as_deref(),
            Self::probe_args(),
            vec![
                (
                    "account/read",
                    json!({ "refreshToken": false }),
                    session::PROBE_TIMEOUT,
                ),
                (
                    "config/read",
                    json!({ "cwd": cwd, "includeLayers": false }),
                    session::EXTRA_TIMEOUT,
                ),
                (MODEL_LIST, model_list_params(), session::EXTRA_TIMEOUT),
            ],
        )
        .await;
        let (account, config, models) = match answers {
            Ok(answers) => {
                let mut answers = answers.into_iter();
                (answers.next(), answers.next(), answers.next())
            }
            Err(e) => (Some(Err(e)), None, None),
        };
        match account {
            Some(Ok(answer)) => (info.login, info.billing) = account_state(&answer),
            Some(Err(e)) => info
                .warnings
                .push(format!("cannot read Codex's login state: {e}")),
            None => {}
        }
        let own_provider = config
            .and_then(Result::ok)
            .is_some_and(|c| args::UserConfig::from_effective(&c["config"]).own_provider);
        // The names of another provider's models are not in Codex's list.
        if !own_provider {
            info.models = self.note_models(models);
            info.automatic_model = newest_sol(&info.models).map(|model| model.id.clone());
        }
        info.executable = Some(found.path);
        info
    }

    async fn quota(&self) -> Option<QuotaSnapshot> {
        let program = self.program().await.ok()?;
        let answer = session::app_server_call(
            &program,
            self.options.codex_home.as_deref(),
            Self::probe_args(),
            "account/rateLimits/read",
            json!({}),
        )
        .await
        .ok()?;
        quota_snapshot(answer)
    }

    async fn prepare(&self, job: &JobSpec, dir: &JobDir) -> Result<LaunchPlan, RuntimeError> {
        // Before anything is started: the job's commands would time out.
        if let Some(refusal) =
            sandbox_refusal(self.interactive_session(), job.definition().permissions)
        {
            return Err(refusal);
        }
        let program = self.program().await?;
        let user = self.user_config(&program, job).await?;
        for skill in &job.definition().skills {
            let found = dir
                .skill_dir(&skill.name)
                .map(|d| d.join(args::SKILL_FILE_NAME))
                .is_some_and(|file| file.is_file());
            if !found {
                return Err(RuntimeError::InvalidPlan(format!(
                    "skill `{}` has no {} in the job directory",
                    skill.name,
                    args::SKILL_FILE_NAME
                )));
            }
        }
        let inherited_otel = args::inherited_otel_vars(std::env::vars_os().map(|(name, _)| name));
        args::build_plan(
            job,
            dir,
            &program,
            self.options.codex_home.as_deref(),
            &user,
            &inherited_otel,
        )
    }

    async fn start(
        &self,
        plan: LaunchPlan,
        io: SessionIo,
    ) -> Result<Box<dyn AgentSession>, RuntimeError> {
        if plan.runtime != RuntimeId::Codex {
            return Err(RuntimeError::InvalidPlan(format!(
                "the Codex runtime cannot start a `{}` plan",
                plan.runtime
            )));
        }
        Ok(Box::new(session::start(plan, io).await?))
    }

    /// The rollout file `thread/start` reported, if it lies inside Codex's `sessions`
    /// directory and is not a credential file.
    async fn collect(&self, session: &SessionRef) -> Result<Vec<Artifact>, RuntimeError> {
        let (Some(transcript), Some(home)) = (&session.transcript, self.codex_home()) else {
            return Ok(Vec::new());
        };
        let resolve = |path: &Path| {
            std::path::absolute(path)
                .and_then(|p| qarig_platform::paths::resolve(&p))
                .ok()
        };
        let (Some(file), Some(sessions)) = (resolve(transcript), resolve(&home.join("sessions")))
        else {
            return Ok(Vec::new());
        };
        let is_credential = file
            .file_name()
            .is_some_and(|name| name.eq_ignore_ascii_case("auth.json"));
        if !qarig_platform::paths::is_within(&file, &sessions) || is_credential || !file.is_file() {
            return Ok(Vec::new());
        }
        let name = file
            .file_name()
            .and_then(|n| n.to_str())
            .and_then(|n| n.parse::<ArtifactName>().ok())
            .unwrap_or_else(|| ArtifactName::new("rollout.jsonl"));
        Ok(vec![Artifact {
            kind: ArtifactKind::Transcript,
            name,
            path: file,
            media_type: Some("application/x-ndjson".to_owned()),
        }])
    }

    /// The rollout's `token_usage_record` lines, Codex's usage of record
    /// ([`rollout_usage`]).
    fn transcript_usage(
        &self,
        session: &SessionRef,
        artifact: &Artifact,
        bytes: &[u8],
    ) -> Option<TranscriptUsage> {
        (artifact.kind == ArtifactKind::Transcript)
            .then(|| rollout_usage(bytes, Some(&session.session_id)))
    }

    /// Codex's completed responses as telemetry usage (cross-checking only; the rollout
    /// is authoritative) and its account id ([`CodexTelemetry`]).
    fn telemetry(&self) -> Option<Arc<dyn TelemetryMapper>> {
        Some(Arc::new(CodexTelemetry))
    }

    /// `CODEX_HOME`'s `config.toml`, `AGENTS.md` and `skills/` (the user's skills),
    /// never `auth.json`. The effective configuration, which adds the system, managed and
    /// project layers, is in the session's report instead.
    fn fingerprint_inputs(&self, _job: &JobSpec) -> Vec<FingerprintInput> {
        self.codex_home()
            .map(|home| codex_inputs(&home))
            .unwrap_or_default()
    }
}

/// What a Codex attempt's fingerprint hashes in `home` (`CODEX_HOME`).
fn codex_inputs(home: &Path) -> Vec<FingerprintInput> {
    let input = |name: &str, format| {
        FingerprintInput::new(format!("codex-home/{name}"), home.join(name), format)
    };
    vec![
        input(args::CONFIG_FILE_NAME, InputFormat::CodexConfig),
        input("AGENTS.md", InputFormat::Plain),
        input("skills", InputFormat::Plain),
    ]
}

#[cfg(test)]
mod tests {
    use qarig_protocol::node::RejectReason;

    use super::*;

    #[test]
    fn login_state_from_account_read() {
        let chatgpt = json!({"account": {"type": "chatgpt", "email": "user@example.test", "planType": "pro"}, "requiresOpenaiAuth": true});
        assert_eq!(
            account_state(&chatgpt),
            (LoginState::LoggedIn, BillingMode::Subscription)
        );
        let api = json!({"account": {"type": "apiKey"}, "requiresOpenaiAuth": true});
        assert_eq!(
            account_state(&api),
            (LoginState::LoggedIn, BillingMode::Api)
        );
        let none = json!({"account": null, "requiresOpenaiAuth": true});
        assert_eq!(
            account_state(&none),
            (LoginState::LoggedOut, BillingMode::Unknown)
        );
        let other = json!({"account": null, "requiresOpenaiAuth": false});
        assert_eq!(
            account_state(&other),
            (LoginState::Unknown, BillingMode::Unknown)
        );
    }

    #[test]
    fn quota_from_rate_limits() {
        let answer = json!({
            "rateLimits": {"limitId": "codex", "planType": "pro", "primary": {"usedPercent": 100, "windowDurationMins": 300}},
            "rateLimitsByLimitId": {
                "codex": {"limitId": "codex", "primary": {"usedPercent": 100}},
                "codex_other": {"limitId": "codex_other", "secondary": {"usedPercent": 5}}
            }
        });
        let quota = quota_snapshot(answer).unwrap_or_else(|| panic!("no quota"));
        assert_eq!(quota.plan.as_deref(), Some("pro"));
        assert_eq!(quota.windows.len(), 2);
        assert!(quota.is_exhausted());
        let main: Vec<_> = quota.windows.iter().map(|w| w.main).collect();
        assert_eq!(main, [Some(true), Some(false)]);
        // The limit shown first is another one than the account's main limit.
        let quota = quota_snapshot(json!({
            "rateLimits": {"limitId": "codex_other", "primary": {"usedPercent": 5}},
            "rateLimitsByLimitId": {
                "codex": {"limitId": "codex", "primary": {"usedPercent": 100}},
                "codex_other": {"limitId": "codex_other", "primary": {"usedPercent": 5}}
            }
        }))
        .unwrap_or_else(|| panic!("no quota"));
        let main: Vec<_> = quota
            .windows
            .iter()
            .map(|w| (w.limit_id.as_str(), w.main))
            .collect();
        assert_eq!(
            main,
            [
                ("codex_other/primary", Some(false)),
                ("primary", Some(true))
            ]
        );
        assert!(quota_snapshot(json!({})).is_none());
    }

    /// Usage is read from the rollout transcript only, with the session as the fallback
    /// thread.
    #[test]
    fn usage_comes_from_the_transcript() {
        use qarig_protocol::ids::{AttemptNo, JobId, LeaseEpoch, SessionId};
        use qarig_protocol::usage::UsageSource;

        let runtime = CodexRuntime::new(CodexOptions::new());
        let session = SessionRef {
            runtime: RuntimeId::Codex,
            job: JobId::new(7),
            attempt: AttemptNo::FIRST,
            lease_epoch: LeaseEpoch::new(9),
            session_id: SessionId::new("thr_7"),
            job_dir: PathBuf::from("jobs/7-1-9"),
            working_dir: PathBuf::from("/home/me/project"),
            transcript: None,
            runtime_version: None,
        };
        let artifact = |kind| Artifact {
            kind,
            name: ArtifactName::new("rollout.jsonl"),
            path: PathBuf::from("rollout.jsonl"),
            media_type: None,
        };
        let line = br#"{"type":"token_usage_record","payload":{"response_id":"resp_1","usage":{"input_tokens":5,"output_tokens":1}}}"#;
        let usage = runtime
            .transcript_usage(&session, &artifact(ArtifactKind::Transcript), line)
            .unwrap_or_else(|| panic!("no usage"));
        assert_eq!(usage.source, UsageSource::CodexRollout);
        assert_eq!(usage.records.len(), 1);
        assert_eq!(usage.records[0].session_id, Some(SessionId::new("thr_7")));
        assert!(
            runtime
                .transcript_usage(&session, &artifact(ArtifactKind::File), line)
                .is_none()
        );
    }

    #[test]
    fn fingerprint_inputs_are_codex_home_files() {
        let runtime = CodexRuntime::new(CodexOptions::new().with_codex_home("/home/me/.codex"));
        let inputs = codex_inputs(Path::new("/home/me/.codex"));
        let labels: Vec<&str> = inputs.iter().map(|i| i.label.as_str()).collect();
        assert_eq!(
            labels,
            [
                "codex-home/config.toml",
                "codex-home/AGENTS.md",
                "codex-home/skills"
            ]
        );
        assert_eq!(inputs[0].format, InputFormat::CodexConfig);
        assert_eq!(
            inputs[0].path,
            Path::new("/home/me/.codex").join("config.toml")
        );
        assert!(inputs.iter().all(|i| !i.path.ends_with("auth.json")));
        assert_eq!(runtime.codex_home().map(|h| codex_inputs(&h)), Some(inputs));
    }

    #[test]
    fn options_build() {
        let options = CodexOptions::new()
            .with_executable("fake-codex")
            .with_codex_home("codex-home");
        let runtime = CodexRuntime::new(options);
        assert_eq!(runtime.id(), RuntimeId::Codex);
        // Skills, telemetry and a structured verdict.
        let capabilities = runtime.capabilities();
        assert!(capabilities.skills && capabilities.structured_verdict);
        assert!(capabilities.telemetry);
        assert_eq!(runtime.executable(), Some(Path::new("fake-codex")));
        assert_eq!(
            runtime.options().codex_home.as_deref(),
            Some(Path::new("codex-home"))
        );
        // Unset, the operating system answers (always interactive outside Windows).
        assert_eq!(
            runtime.interactive_session(),
            qarig_platform::interactive_session()
        );
        let session_0 = CodexRuntime::new(CodexOptions::new().with_interactive_session(false));
        assert_eq!(session_0.interactive_session(), Some(false));
    }

    #[test]
    fn only_sandboxed_jobs_are_refused_outside_the_desktop_session() {
        let refused = |interactive, permissions| {
            sandbox_refusal(interactive, permissions).map(|e| (e.reject_reason(), e.to_string()))
        };
        for permissions in [Permissions::ReadOnly, Permissions::WorkspaceWrite] {
            let (reason, text) = refused(Some(false), permissions)
                .unwrap_or_else(|| panic!("{permissions:?} accepted in session 0"));
            assert_eq!(reason, Some(RejectReason::RuntimeUnavailable));
            assert!(text.contains("session 0"), "{text}");
            assert!(text.contains("desktop session"), "{text}");
            // Not a way out: nodes allow it only when `max_permissions` says so, which
            // `qarig init` does not write, and it is advised against on the hub's
            // machine (architecture §10).
            assert!(!text.contains("full-access"), "{text}");
            // In the desktop session, and when the session cannot be told, it runs.
            assert!(refused(Some(true), permissions).is_none());
            assert!(refused(None, permissions).is_none());
        }
        // No sandbox, nothing to time out.
        assert!(refused(Some(false), Permissions::FullAccess).is_none());
    }
}
