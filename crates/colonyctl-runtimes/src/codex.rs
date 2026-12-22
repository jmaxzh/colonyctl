//! The Codex runtime: drives `codex app-server` over JSON-RPC on stdio (architecture §4
//! and §8; the table in the crate documentation shows how it maps onto [`Runtime`]).
//!
//! Status: M1a scaffolding. The interface is fixed; the bodies return
//! [`RuntimeError::NotImplemented`].
//!
//! Tests point [`CodexOptions::executable`] at the `fake-codex` test double
//! (`crates/colonyctl-testkit`) and [`CodexOptions::codex_home`] at a temporary
//! directory; no test runs the real Codex CLI.

use std::path::{Path, PathBuf};

use async_trait::async_trait;
use colonyctl_protocol::domain::RuntimeId;

use crate::RuntimeError;
use crate::info::{QuotaSnapshot, RuntimeInfo};
use crate::io::SessionIo;
use crate::job::{JobDir, JobSpec};
use crate::plan::LaunchPlan;
use crate::runtime::{AgentSession, Artifact, Runtime, SessionRef};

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
}

impl CodexOptions {
    /// Options that detect everything.
    pub fn new() -> Self {
        Self::default()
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
}

impl CodexRuntime {
    /// A Codex runtime with `options`. Does not touch the file system; problems are
    /// reported by [`Runtime::detect`].
    pub fn new(options: CodexOptions) -> Self {
        Self { options }
    }

    /// The options the runtime was created with.
    pub fn options(&self) -> &CodexOptions {
        &self.options
    }

    /// The executable override, if any.
    pub fn executable(&self) -> Option<&Path> {
        self.options.executable.as_deref()
    }
}

#[async_trait]
impl Runtime for CodexRuntime {
    fn id(&self) -> RuntimeId {
        RuntimeId::Codex
    }

    async fn detect(&self) -> RuntimeInfo {
        let mut info = RuntimeInfo::not_installed(self.id());
        info.warnings
            .push("the Codex runtime is not implemented yet".to_owned());
        info
    }

    async fn quota(&self) -> Option<QuotaSnapshot> {
        None
    }

    async fn prepare(&self, _job: &JobSpec, _dir: &JobDir) -> Result<LaunchPlan, RuntimeError> {
        Err(RuntimeError::NotImplemented("CodexRuntime::prepare"))
    }

    async fn start(
        &self,
        _plan: LaunchPlan,
        _io: SessionIo,
    ) -> Result<Box<dyn AgentSession>, RuntimeError> {
        Err(RuntimeError::NotImplemented("CodexRuntime::start"))
    }

    async fn resume(
        &self,
        _plan: LaunchPlan,
        _previous: &SessionRef,
        _io: SessionIo,
    ) -> Result<Box<dyn AgentSession>, RuntimeError> {
        Err(RuntimeError::NotImplemented("CodexRuntime::resume"))
    }

    async fn collect(&self, _session: &SessionRef) -> Result<Vec<Artifact>, RuntimeError> {
        Err(RuntimeError::NotImplemented("CodexRuntime::collect"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn options_build() {
        let options = CodexOptions::new()
            .with_executable("fake-codex")
            .with_codex_home("codex-home");
        let runtime = CodexRuntime::new(options);
        assert_eq!(runtime.id(), RuntimeId::Codex);
        assert_eq!(runtime.executable(), Some(Path::new("fake-codex")));
        assert_eq!(
            runtime.options().codex_home.as_deref(),
            Some(Path::new("codex-home"))
        );
    }
}
