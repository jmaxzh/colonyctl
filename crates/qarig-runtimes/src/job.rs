//! What a runtime is given for an attempt: the [`JobSpec`] and the attempt's
//! [`JobDir`].

use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use qarig_platform::{ATTEMPT_MARKER_ENV_VAR, AttemptMarker};
use qarig_protocol::domain::{AgentDefSnapshot, ResolvedAgentDef, RuntimeId};
use qarig_protocol::ids::{AttemptNo, JobId, LeaseEpoch, TaskId};
use qarig_protocol::node::StartJob;
use qarig_protocol::usage::TokenCounts;

use crate::RuntimeError;
use crate::plan::{EnvValue, LaunchPlan};
use crate::runtime::SessionRef;

/// The environment variable the node sets in every agent process (re-exported from the
/// protocol): the CLI and `qarig mcp` refuse to dispatch when it is set. Runtimes
/// also forward it to the job's MCP servers (Codex: `mcp_servers.<name>.env_vars`), so a
/// `qarig mcp` started for the job refuses too. It guards against accidental
/// recursion, not against a hostile agent.
pub use qarig_protocol::api::JOB_ENV_VAR;

/// One attempt of a job, as a runtime needs it. Built by the node from a `start_job`
/// command while it prepares the attempt (phase `preparing`): after it re-probed the
/// resources, fetched the skill bundles and prepared the working directory, and before it
/// commits `launching` and sends `job_accepted`.
#[derive(Debug, Clone, PartialEq)]
pub struct JobSpec {
    /// The job.
    pub job: JobId,
    /// The job's task.
    pub task: TaskId,
    /// The attempt.
    pub attempt: AttemptNo,
    /// The lease epoch of the assignment.
    pub lease_epoch: LeaseEpoch,
    /// The immutable definition snapshot. Secrets in MCP server `env` and `headers` stay
    /// `${node:NAME}` references; the node resolves them only when it spawns the agent
    /// ([`LaunchPlan::resolve_secrets`]).
    pub agent: AgentDefSnapshot,
    /// The prompt. Always passed to the agent through its stdin protocol, never on the
    /// command line.
    pub prompt: String,
    /// The prepared working directory (an existing directory, or a new git worktree), in
    /// resolved plain form as the node passes it: the agent runs there and reports paths
    /// in that form, and the runtime shows paths inside it relative to it.
    pub working_dir: PathBuf,
    /// Where the agent sends OpenTelemetry for this attempt. `None`: the runtime points the
    /// agent at no endpoint of qarig's (Codex: its exporters off; Claude Code: no
    /// OpenTelemetry variables of qarig's, so the user's own settings apply).
    pub telemetry: Option<TelemetryEndpoint>,
    /// The job's timeout, counted by the node from process start.
    pub timeout: Option<Duration>,
    /// The attempt's marker, set in the agent's environment so that its processes can be
    /// found after a node crash ([`qarig_platform::kill_recorded_tree`]).
    pub marker: AttemptMarker,
    /// The earlier session this one starts as a copy of; `None`: a new session. The earlier one
    /// stays as it is, so several jobs can go on from it.
    pub fork: Option<Fork>,
}

/// An earlier session to go on from, as a copy.
#[derive(Debug, Clone, PartialEq)]
pub struct Fork {
    /// The session.
    pub session: SessionRef,
    /// The cumulative tokens it had used, which the agent goes on counting from.
    pub usage: Option<TokenCounts>,
}

impl JobSpec {
    /// Builds the spec from a `start_job` command and what the node prepared. `marker` is
    /// [`AttemptMarker::new`] with the node's instance id and the lease epoch.
    pub fn from_start_job(
        command: &StartJob,
        working_dir: PathBuf,
        telemetry: Option<TelemetryEndpoint>,
        marker: AttemptMarker,
    ) -> Self {
        Self {
            job: command.job,
            task: command.task.clone(),
            attempt: command.attempt,
            lease_epoch: command.lease_epoch,
            agent: command.agent.clone(),
            prompt: command.prompt.clone(),
            working_dir,
            telemetry,
            timeout: command.timeout_s.map(Duration::from_secs),
            marker,
            fork: None,
        }
    }

    /// The resolved definition.
    pub fn definition(&self) -> &ResolvedAgentDef {
        &self.agent.definition
    }

    /// The definition's runtime.
    pub fn runtime(&self) -> &RuntimeId {
        &self.agent.definition.runtime
    }

    /// Environment variables every agent process gets, whatever the runtime:
    /// [`JOB_ENV_VAR`] with the job number and [`ATTEMPT_MARKER_ENV_VAR`] with the
    /// attempt's marker. Runtimes start their plan's environment from this.
    pub fn base_env(&self) -> Vec<(String, EnvValue)> {
        vec![
            (
                JOB_ENV_VAR.to_owned(),
                EnvValue::Literal(self.job.get().to_string()),
            ),
            (
                ATTEMPT_MARKER_ENV_VAR.to_owned(),
                EnvValue::Literal(self.marker.value().to_owned()),
            ),
        ]
    }
}

/// An OpenTelemetry receiver endpoint on the node, one per attempt, so that data is
/// attributed by endpoint (architecture §9.1). The node fills it while it prepares the
/// attempt, unless `[node] telemetry = false`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TelemetryEndpoint {
    /// The base URL, `http://127.0.0.1:<port>/otlp/<token>`; signals go to `/v1/logs`,
    /// `/v1/metrics` and `/v1/traces` below it.
    pub base_url: String,
    /// The resource attributes to attach: `qarig.job_id` and `qarig.attempt`.
    pub resource_attributes: Vec<(String, String)>,
}

/// The directory of one attempt on the node: `<data dir>/jobs/<job>-<attempt>-<lease
/// epoch>/`. The lease epoch makes the name unique even when a hub restored from a backup
/// hands out a job id again. The node keeps the attempt's launch record at least as long
/// as the directory.
///
/// | Path | Content |
/// |---|---|
/// | `protocol.ndjson` | the raw archive ([`crate::RawArchive`]) |
/// | `launch.json` | the launch plan as prepared, secrets still as references |
/// | `session.json` | the [`crate::SessionRef`] once the session started |
/// | `skills/<name>/` | skill bundles, unpacked by the node before `prepare` |
/// | `config/` | files the runtime generates (MCP configuration, output schemas) |
/// | `plugin/` | Claude Code: the job's skills as a plugin (`--plugin-dir`), copied from `skills/` |
/// | `otel/` | telemetry the attempt's endpoint received (`otlp.bin`) |
/// | `artifacts/` | files collected for upload |
///
/// The working directory is separate (the dispatched directory or a git worktree).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct JobDir {
    root: PathBuf,
}

impl JobDir {
    /// The directory under the node's data directory that holds all job directories.
    pub const JOBS_DIR_NAME: &'static str = "jobs";
    /// The raw archive's file name.
    pub const RAW_ARCHIVE_FILE_NAME: &'static str = "protocol.ndjson";
    /// The launch plan's file name.
    pub const LAUNCH_PLAN_FILE_NAME: &'static str = "launch.json";
    /// The session reference's file name.
    pub const SESSION_FILE_NAME: &'static str = "session.json";

    /// Wraps an existing path.
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    /// The directory of an attempt below the node's data directory. Names are short
    /// because Windows paths are limited to 260 characters without long-path support.
    pub fn for_attempt(
        data_dir: &Path,
        job: JobId,
        attempt: AttemptNo,
        lease_epoch: LeaseEpoch,
    ) -> Self {
        Self::new(data_dir.join(Self::JOBS_DIR_NAME).join(format!(
            "{}-{}-{}",
            job.get(),
            attempt.get(),
            lease_epoch.get()
        )))
    }

    /// The directory itself.
    pub fn path(&self) -> &Path {
        &self.root
    }

    /// `protocol.ndjson`.
    pub fn raw_archive(&self) -> PathBuf {
        self.root.join(Self::RAW_ARCHIVE_FILE_NAME)
    }

    /// `launch.json`.
    pub fn launch_plan(&self) -> PathBuf {
        self.root.join(Self::LAUNCH_PLAN_FILE_NAME)
    }

    /// `session.json`.
    pub fn session_file(&self) -> PathBuf {
        self.root.join(Self::SESSION_FILE_NAME)
    }

    /// `skills/`.
    pub fn skills_dir(&self) -> PathBuf {
        self.root.join("skills")
    }

    /// `skills/<name>/`, or `None` if `name` is not a single plain path component that
    /// names the same file on every platform
    /// ([`qarig_platform::paths::portable_name_problem`]).
    pub fn skill_dir(&self, name: &str) -> Option<PathBuf> {
        is_plain_component(name).then(|| self.skills_dir().join(name))
    }

    /// `config/`.
    pub fn config_dir(&self) -> PathBuf {
        self.root.join("config")
    }

    /// `otel/`.
    pub fn telemetry_dir(&self) -> PathBuf {
        self.root.join("otel")
    }

    /// `artifacts/`.
    pub fn artifacts_dir(&self) -> PathBuf {
        self.root.join("artifacts")
    }

    /// Creates the directory and its subdirectories.
    pub fn create(&self) -> Result<(), RuntimeError> {
        for dir in [
            self.root.clone(),
            self.skills_dir(),
            self.config_dir(),
            self.telemetry_dir(),
            self.artifacts_dir(),
        ] {
            std::fs::create_dir_all(&dir)
                .map_err(|e| RuntimeError::io("create directory", &dir, e))?;
        }
        Ok(())
    }

    /// Resolves a path relative to the job directory, refusing anything that would leave
    /// it (absolute paths, `..`).
    pub fn resolve(&self, relative: &Path) -> Result<PathBuf, RuntimeError> {
        let plain = relative
            .components()
            .all(|c| matches!(c, Component::Normal(_)));
        if relative.as_os_str().is_empty() || !plain {
            return Err(RuntimeError::InvalidPlan(format!(
                "`{}` is not a relative path inside the job directory",
                relative.display()
            )));
        }
        Ok(self.root.join(relative))
    }

    /// Writes the plan's files, makes its copies ([`crate::PlannedCopy`]) and writes the
    /// plan itself (`launch.json`). Secrets are still references at this point; a plan
    /// with resolved secrets cannot be serialised.
    pub fn write_plan(&self, plan: &LaunchPlan) -> Result<(), RuntimeError> {
        for file in &plan.files {
            let path = self.resolve(&file.path)?;
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)
                    .map_err(|e| RuntimeError::io("create directory", parent, e))?;
            }
            if file.private {
                qarig_platform::write_private_file(&path, file.contents.as_bytes())?;
            } else {
                std::fs::write(&path, &file.contents)
                    .map_err(|e| RuntimeError::io("write", &path, e))?;
            }
        }
        for copy in &plan.copies {
            let from = self.resolve(&copy.from)?;
            let to = self.resolve(&copy.to)?;
            copy_tree(&from, &to)?;
        }
        let json = serde_json::to_vec_pretty(plan)
            .map_err(|e| RuntimeError::InvalidPlan(format!("cannot serialise the plan: {e}")))?;
        let path = self.launch_plan();
        std::fs::write(&path, json).map_err(|e| RuntimeError::io("write", &path, e))
    }

    /// Reads `launch.json` back, for diagnostics. A node never restarts an attempt from
    /// it: an attempt found unfinished after a node restart is reported `lost`.
    pub fn read_plan(&self) -> Result<LaunchPlan, RuntimeError> {
        let path = self.launch_plan();
        let bytes = std::fs::read(&path).map_err(|e| RuntimeError::io("read", &path, e))?;
        serde_json::from_slice(&bytes)
            .map_err(|e| RuntimeError::InvalidPlan(format!("{}: {e}", path.display())))
    }
}

/// Copies the directory `from` to `to`, regular files and directories only: anything else
/// (a symbolic link, which could point outside the job directory) refuses the copy.
fn copy_tree(from: &Path, to: &Path) -> Result<(), RuntimeError> {
    let meta = std::fs::symlink_metadata(from).map_err(|e| RuntimeError::io("read", from, e))?;
    if !meta.is_dir() {
        return Err(RuntimeError::InvalidPlan(format!(
            "{} is not a directory",
            from.display()
        )));
    }
    std::fs::create_dir_all(to).map_err(|e| RuntimeError::io("create directory", to, e))?;
    let entries = std::fs::read_dir(from).map_err(|e| RuntimeError::io("read", from, e))?;
    for entry in entries {
        let entry = entry.map_err(|e| RuntimeError::io("read", from, e))?;
        let source = entry.path();
        let target = to.join(entry.file_name());
        let kind = entry
            .file_type()
            .map_err(|e| RuntimeError::io("read", &source, e))?;
        if kind.is_dir() {
            copy_tree(&source, &target)?;
        } else if kind.is_file() {
            std::fs::copy(&source, &target).map_err(|e| RuntimeError::io("copy", &source, e))?;
        } else {
            return Err(RuntimeError::InvalidPlan(format!(
                "{} is neither a regular file nor a directory",
                source.display()
            )));
        }
    }
    Ok(())
}

fn is_plain_component(name: &str) -> bool {
    let mut components = Path::new(name).components();
    matches!(components.next(), Some(Component::Normal(c)) if c == name)
        && components.next().is_none()
        && qarig_platform::paths::is_portable_name(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layout() {
        let dir = JobDir::for_attempt(
            Path::new("data"),
            JobId::new(12),
            AttemptNo::new(2),
            LeaseEpoch::new(57),
        );
        assert_eq!(dir.path(), Path::new("data").join("jobs").join("12-2-57"));
        assert!(dir.raw_archive().ends_with("protocol.ndjson"));
        assert!(dir.skill_dir("api-test-kit").is_some());
        assert!(dir.skill_dir("../x").is_none());
        assert!(dir.skill_dir("a/b").is_none());
        // Names that mean another file on Windows, refused on every platform.
        for name in ["CON", "nul.md", "com1", "kit.", "kit ", "kit:x"] {
            assert!(dir.skill_dir(name).is_none(), "{name}");
        }
        assert!(dir.resolve(Path::new("config/mcp.json")).is_ok());
        assert!(dir.resolve(Path::new("../escape")).is_err());
        assert!(dir.resolve(Path::new("")).is_err());
    }

    #[test]
    fn plans_copy_directories_inside_the_job_directory() {
        use crate::plan::{PlannedCopy, PlannedFile};
        let temp = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let dir = JobDir::new(temp.path().join("12-1-57"));
        dir.create().unwrap_or_else(|e| panic!("{e}"));
        let skill = dir.skill_dir("kit").unwrap_or_else(|| panic!("bad name"));
        std::fs::create_dir_all(skill.join("scripts")).unwrap_or_else(|e| panic!("{e}"));
        std::fs::write(skill.join("SKILL.md"), "# Kit\n").unwrap_or_else(|e| panic!("{e}"));
        std::fs::write(skill.join("scripts").join("run.sh"), "echo\n")
            .unwrap_or_else(|e| panic!("{e}"));
        let mut plan = LaunchPlan {
            runtime: RuntimeId::ClaudeCode,
            program: PathBuf::from("claude"),
            args: vec![],
            env: Default::default(),
            mcp_env: Default::default(),
            env_remove: vec![],
            cwd: PathBuf::from("."),
            files: vec![PlannedFile {
                path: PathBuf::from("plugin/.claude-plugin/plugin.json"),
                contents: "{}".into(),
                private: false,
            }],
            copies: vec![PlannedCopy {
                from: PathBuf::from("skills/kit"),
                to: PathBuf::from("plugin/skills/kit"),
            }],
            session: serde_json::Value::Null,
        };
        dir.write_plan(&plan).unwrap_or_else(|e| panic!("{e}"));
        let copied = dir.path().join("plugin").join("skills").join("kit");
        assert_eq!(
            std::fs::read_to_string(copied.join("scripts").join("run.sh"))
                .ok()
                .as_deref(),
            Some("echo\n")
        );
        assert!(copied.join("SKILL.md").is_file());
        assert!(dir.read_plan().is_ok_and(|read| read.copies == plan.copies));

        // Nothing outside the job directory, and only directories.
        for (from, to) in [
            ("../x", "plugin/x"),
            ("skills/kit", "../../x"),
            ("launch.json", "x"),
        ] {
            plan.copies = vec![PlannedCopy {
                from: PathBuf::from(from),
                to: PathBuf::from(to),
            }];
            assert!(dir.write_plan(&plan).is_err(), "{from} -> {to}");
        }
    }
}
