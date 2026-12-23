//! The launch plan: everything needed to start an agent process, computed by
//! [`crate::Runtime::prepare`] and executed by [`crate::Runtime::start`].
//!
//! Between the two, while it prepares the attempt, the node writes the plan's files and
//! `launch.json` into the job directory and resolves `${node:NAME}` secret references
//! from the OS credential store; then it commits `launching(job, attempt, lease_epoch)`.
//! Secrets therefore never reach disk, the hub or a command line.
//!
//! Secrets are for MCP servers only, so they live in [`LaunchPlan::mcp_env`], apart from
//! the agent's own environment ([`LaunchPlan::env`], which may not hold any). The MCP
//! servers are children of the agent CLI, so the values still pass through the agent
//! process's environment; a runtime must keep these variables out of the environment of
//! the commands the agent runs (Codex: `mcp_servers.<name>.env_vars` to forward them and
//! `shell_environment_policy.exclude` with [`LaunchPlan::mcp_env_names`]). Claude Code has
//! no such setting: its Bash tool can read them, a documented residual risk.

use std::collections::BTreeMap;
use std::fmt;
use std::path::PathBuf;
use std::process::Stdio;

use colonyctl_protocol::domain::{RuntimeId, node_secret_refs};
use serde::{Deserialize, Serialize};
use tokio::process::Command;

use crate::RuntimeError;
use crate::redact::Redactor;

/// How to start an agent.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LaunchPlan {
    /// The runtime that made the plan.
    pub runtime: RuntimeId,
    /// The program, usually the absolute path found by [`crate::Runtime::detect`].
    pub program: PathBuf,
    /// Arguments. Never contain the prompt or secret values.
    pub args: Vec<String>,
    /// Environment variables set for the agent, on top of the node's environment. Never
    /// holds secret references ([`EnvValue::WithSecrets`]); those belong in `mcp_env`.
    pub env: BTreeMap<String, EnvValue>,
    /// Environment variables meant for the job's MCP servers, by server name, then by
    /// variable. They are set in the agent process too (the agent CLI starts the servers)
    /// and must be kept out of its tools' environment. Variable names must not repeat
    /// across servers or with `env`.
    #[serde(default)]
    pub mcp_env: BTreeMap<String, BTreeMap<String, EnvValue>>,
    /// Environment variables removed from the node's environment (for example an API key
    /// that would switch the agent to API billing).
    #[serde(default)]
    pub env_remove: Vec<String>,
    /// The working directory.
    pub cwd: PathBuf,
    /// Files the node writes into the job directory before starting the agent.
    #[serde(default)]
    pub files: Vec<PlannedFile>,
    /// Directories the node copies inside the job directory before starting the agent,
    /// after writing [`LaunchPlan::files`] (for example a skill the node unpacked into
    /// `skills/<name>/`, copied into the plugin directory a Claude Code job loads).
    #[serde(default)]
    pub copies: Vec<PlannedCopy>,
    /// Settings `start` needs that are not part of the command line (for Codex: the
    /// `thread/start` and `turn/start` parameters, skill paths, the MCP servers expected
    /// to be active). Owned by the runtime; the node stores it with the plan and does not
    /// interpret it.
    #[serde(default)]
    pub session: serde_json::Value,
}

/// The value of an environment variable in a plan.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum EnvValue {
    /// Used as written.
    Literal(String),
    /// Contains `${node:NAME}` references that the node resolves at spawn time.
    WithSecrets(String),
    /// A value with its secrets resolved. Exists only in memory: serialising a plan that
    /// holds one fails, and `Debug` does not show it.
    #[serde(skip)]
    Resolved(SecretValue),
}

impl fmt::Debug for EnvValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Literal(value) => f.debug_tuple("Literal").field(value).finish(),
            Self::WithSecrets(value) => f.debug_tuple("WithSecrets").field(value).finish(),
            Self::Resolved(_) => f.write_str("Resolved(***)"),
        }
    }
}

impl EnvValue {
    /// A value from a definition: `WithSecrets` if it contains a `${node:` reference,
    /// otherwise `Literal`.
    pub fn from_definition(value: &str) -> Self {
        if value.contains(colonyctl_protocol::domain::NODE_SECRET_PREFIX) {
            Self::WithSecrets(value.to_owned())
        } else {
            Self::Literal(value.to_owned())
        }
    }
}

/// A resolved secret value. `Debug` and `Display` print `***`.
#[derive(Clone, PartialEq, Eq)]
pub struct SecretValue(String);

impl SecretValue {
    /// Wraps a value.
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    /// The value. Only pass it to the agent's environment.
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for SecretValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("***")
    }
}

/// A file the node writes into the job directory before the agent starts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlannedFile {
    /// Path relative to the job directory (no `..`, not absolute).
    pub path: PathBuf,
    /// UTF-8 content.
    pub contents: String,
    /// Whether only the current user may read it.
    #[serde(default)]
    pub private: bool,
}

/// A directory the node copies inside the job directory before the agent starts
/// ([`crate::JobDir::write_plan`]). Both paths are relative to the job directory and may
/// not leave it; only regular files and directories are copied (a symbolic link or any
/// other kind of file refuses the plan), and existing files at the destination are
/// replaced.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlannedCopy {
    /// The directory to copy, relative to the job directory.
    pub from: PathBuf,
    /// Where to copy it, relative to the job directory.
    pub to: PathBuf,
}

/// Where the node gets secret values from (the OS credential store, or a user-only file
/// as a fallback).
pub trait SecretSource {
    /// The value of the secret `name`, if known.
    fn secret(&self, name: &str) -> Option<String>;
}

impl<F: Fn(&str) -> Option<String>> SecretSource for F {
    fn secret(&self, name: &str) -> Option<String> {
        self(name)
    }
}

impl LaunchPlan {
    /// Checks that `env` holds no secret references and that no variable name is set
    /// twice (in `env` and `mcp_env`, or for two MCP servers).
    pub fn validate(&self) -> Result<(), RuntimeError> {
        if let Some((name, _)) = self
            .env
            .iter()
            .find(|(_, value)| matches!(value, EnvValue::WithSecrets(_)))
        {
            return Err(RuntimeError::InvalidPlan(format!(
                "`{name}` holds a secret reference in the agent's own environment; secrets belong to MCP servers"
            )));
        }
        let mut seen: Vec<&str> = self.env.keys().map(String::as_str).collect();
        for (server, vars) in &self.mcp_env {
            for name in vars.keys() {
                if seen.contains(&name.as_str()) {
                    return Err(RuntimeError::InvalidPlan(format!(
                        "environment variable `{name}` of MCP server `{server}` is set twice"
                    )));
                }
                seen.push(name);
            }
        }
        Ok(())
    }

    /// Names of all secrets the plan refers to, sorted, without duplicates.
    pub fn secret_names(&self) -> Result<Vec<String>, RuntimeError> {
        self.validate()?;
        let mut names = Vec::new();
        for value in self.mcp_env.values().flat_map(BTreeMap::values) {
            if let EnvValue::WithSecrets(template) = value {
                let refs = node_secret_refs(template)
                    .map_err(|e| RuntimeError::InvalidPlan(e.to_string()))?;
                names.extend(refs.into_iter().map(str::to_owned));
            }
        }
        names.sort();
        names.dedup();
        Ok(names)
    }

    /// The names of the variables in `mcp_env`, sorted: what a runtime keeps out of the
    /// environment of the agent's tools.
    pub fn mcp_env_names(&self) -> Vec<String> {
        let mut names: Vec<String> = self
            .mcp_env
            .values()
            .flat_map(|vars| vars.keys().cloned())
            .collect();
        names.sort();
        names.dedup();
        names
    }

    /// Returns a copy with every `${node:NAME}` reference in `mcp_env` replaced by its
    /// value, and registers the values with `redactor` so they are masked in everything
    /// that leaves the node. The copy cannot be serialised.
    pub fn resolve_secrets(
        &self,
        source: &dyn SecretSource,
        redactor: &Redactor,
    ) -> Result<LaunchPlan, RuntimeError> {
        self.validate()?;
        let mut resolved = self.clone();
        for value in resolved.mcp_env.values_mut().flat_map(BTreeMap::values_mut) {
            let EnvValue::WithSecrets(template) = value else {
                continue;
            };
            let mut text = template.clone();
            for name in
                node_secret_refs(template).map_err(|e| RuntimeError::InvalidPlan(e.to_string()))?
            {
                let secret = source
                    .secret(name)
                    .ok_or_else(|| RuntimeError::MissingSecret(name.to_owned()))?;
                redactor.add(&secret);
                let reference =
                    format!("{}{name}}}", colonyctl_protocol::domain::NODE_SECRET_PREFIX);
                text = text.replace(&reference, &secret);
            }
            *value = EnvValue::Resolved(SecretValue(text));
        }
        Ok(resolved)
    }

    /// Builds the command to spawn: program, arguments, environment (`env`, then
    /// `mcp_env`), working directory, and all three standard streams piped. Fails if a
    /// secret reference is unresolved.
    pub fn command(&self) -> Result<Command, RuntimeError> {
        self.validate()?;
        let mut command = Command::new(&self.program);
        command
            .args(&self.args)
            .current_dir(&self.cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for name in &self.env_remove {
            command.env_remove(name);
        }
        for (name, value) in self
            .env
            .iter()
            .chain(self.mcp_env.values().flat_map(|vars| vars.iter()))
        {
            match value {
                EnvValue::Literal(text) => command.env(name, text),
                EnvValue::Resolved(secret) => command.env(name, secret.expose()),
                EnvValue::WithSecrets(_) => {
                    return Err(RuntimeError::InvalidPlan(format!(
                        "environment variable `{name}` still has unresolved secret references"
                    )));
                }
            };
        }
        Ok(command)
    }
}

/// The prefix of OpenTelemetry's environment variables, removed from an agent's
/// environment so that the job's telemetry goes only to its endpoint.
pub(crate) const OTEL_ENV_PREFIX: &str = "OTEL_";

/// Whether `name` is an OpenTelemetry variable (`OTEL_*`), compared without regard to case
/// as Windows compares environment variable names (on Unix a lower-case name is not read by
/// the exporters, and removing it is harmless).
pub(crate) fn is_otel_var(name: &str) -> bool {
    name.get(..OTEL_ENV_PREFIX.len())
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(OTEL_ENV_PREFIX))
}

/// The names of the `OTEL_*` variables in `vars` (the node's environment), compared
/// without regard to case ([`is_otel_var`]).
pub(crate) fn inherited_otel_vars<K: AsRef<std::ffi::OsStr>>(
    vars: impl IntoIterator<Item = K>,
) -> Vec<String> {
    vars.into_iter()
        .filter_map(|name| name.as_ref().to_str().map(str::to_owned))
        .filter(|name| is_otel_var(name))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plan() -> LaunchPlan {
        LaunchPlan {
            runtime: RuntimeId::Codex,
            program: PathBuf::from("codex"),
            args: vec!["app-server".into()],
            env: BTreeMap::from([("PLAIN".into(), EnvValue::from_definition("x"))]),
            mcp_env: BTreeMap::from([(
                "mobile".into(),
                BTreeMap::from([(
                    "TOKEN".into(),
                    EnvValue::from_definition("Bearer ${node:API_TOKEN}"),
                )]),
            )]),
            env_remove: vec![],
            cwd: PathBuf::from("."),
            files: vec![],
            copies: vec![],
            session: serde_json::Value::Null,
        }
    }

    #[test]
    fn secrets_are_resolved_in_memory_only() {
        let plan = plan();
        assert_eq!(plan.secret_names().ok(), Some(vec!["API_TOKEN".to_owned()]));
        assert!(serde_json::to_string(&plan).is_ok());
        assert!(plan.command().is_err());

        let redactor = Redactor::default();
        let source = |name: &str| (name == "API_TOKEN").then(|| "s3cr3t-value".to_owned());
        let resolved = plan
            .resolve_secrets(&source, &redactor)
            .unwrap_or_else(|e| panic!("{e}"));
        assert!(serde_json::to_string(&resolved).is_err());
        assert!(!format!("{resolved:?}").contains("s3cr3t"));
        assert!(resolved.command().is_ok());
        assert_eq!(redactor.redact_str("x s3cr3t-value y"), "x ************ y");

        let missing = |_: &str| None;
        assert!(matches!(
            plan.resolve_secrets(&missing, &redactor),
            Err(RuntimeError::MissingSecret(name)) if name == "API_TOKEN"
        ));
        assert_eq!(plan.mcp_env_names(), vec!["TOKEN".to_owned()]);
    }

    #[test]
    fn secrets_are_refused_in_the_agents_own_environment() {
        let mut leaky = plan();
        leaky
            .env
            .insert("KEY".into(), EnvValue::from_definition("${node:API_TOKEN}"));
        assert!(matches!(
            leaky.validate(),
            Err(RuntimeError::InvalidPlan(_))
        ));
        assert!(leaky.secret_names().is_err());
        let mut twice = plan();
        twice
            .env
            .insert("TOKEN".into(), EnvValue::from_definition("x"));
        assert!(twice.validate().is_err());
    }

    #[test]
    fn plan_round_trips() {
        let plan = plan();
        let json = serde_json::to_string(&plan).unwrap_or_default();
        let back: LaunchPlan = serde_json::from_str(&json).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(back, plan);
    }
}
