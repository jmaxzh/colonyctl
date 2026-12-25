use std::collections::BTreeMap;
use std::path::PathBuf;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::ConfigError;
use crate::domain::{AgentDef, DefinitionError, McpServerDef};
use crate::ids::{AgentName, Label, NodeName};

/// `qarig.toml`: the hub's configuration.
///
/// ```toml
/// [hub]
/// api_port = 7600
///
/// [agents.android-tester]
/// runtime = "codex"
/// mcp = ["mobile"]
/// requires = { resources = ["phone"] }
///
/// [mcp.mobile]
/// command = "npx"
/// args = ["-y", "some-mobile-mcp"]
///
/// [nodes.win-laptop]
/// priority = 20
/// ```
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct HubConfig {
    /// Hub settings.
    #[serde(default)]
    pub hub: HubSettings,
    /// Agent definitions by name.
    #[serde(default)]
    pub agents: BTreeMap<AgentName, AgentDef>,
    /// MCP server definitions by name.
    #[serde(default)]
    pub mcp: BTreeMap<String, McpServerDef>,
    /// Per-node settings kept on the hub, by node name.
    #[serde(default)]
    pub nodes: BTreeMap<NodeName, NodeEntry>,
}

/// `[hub]`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct HubSettings {
    /// The API, board and MCP backend port, on 127.0.0.1 only.
    pub api_port: u16,
    /// The node protocol port.
    pub node_port: u16,
    /// The data directory; defaults to `QARIG_HOME` or the platform's data directory.
    pub data_dir: Option<PathBuf>,
    /// The timeout of jobs dispatched without one, in seconds; `None` means no timeout.
    pub default_timeout_s: Option<u64>,
    /// The most unfinished jobs one task may have (`task_job_limit`). Tasks are named by
    /// the caller, so this limit alone does not bound a dispatcher that invents task names;
    /// `max_unfinished_jobs` does.
    pub max_unfinished_jobs_per_task: u32,
    /// The most unfinished jobs the hub accepts in total, whoever dispatched them
    /// (`job_limit`).
    pub max_unfinished_jobs: u32,
    /// A running job without activity for this long is shown as quiet, in seconds.
    pub quiet_after_s: u64,
    /// How long an agent may wait for an answer to its question before its job ends as blocked,
    /// in seconds. The job keeps its node's resources meanwhile. `0`: agents cannot ask.
    pub question_wait_s: u32,
    /// How long a node may stay offline before its attempts are `lost`, in seconds. Once
    /// a job was ended as `lost` this way and its waiters were woken, its outcome stays;
    /// a `job_finished` that arrives later is recorded on the attempt only.
    pub lost_after_s: u64,
    /// How long nodes wait after an interrupt before ending the process tree, in seconds.
    pub stop_grace_s: u32,
    /// How many days the hub keeps the files nodes uploaded for a job (raw output,
    /// transcripts, telemetry) after the job finished; `0` keeps them for good. Steps,
    /// usage and results stay in the database either way.
    pub keep_files_days: u32,
}

impl Default for HubSettings {
    fn default() -> Self {
        Self {
            api_port: crate::api::DEFAULT_API_PORT,
            node_port: crate::node::DEFAULT_NODE_PORT,
            data_dir: None,
            default_timeout_s: None,
            max_unfinished_jobs_per_task: 20,
            max_unfinished_jobs: 100,
            quiet_after_s: 600,
            question_wait_s: 1800,
            lost_after_s: 900,
            stop_grace_s: 30,
            keep_files_days: 30,
        }
    }
}

/// `[nodes.<name>]`: what the hub keeps about a node. Node tokens are not configured here;
/// they live in the hub's database as derived keys.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct NodeEntry {
    /// A description for people.
    pub description: Option<String>,
    /// Scheduling priority; higher runs first. The hub's own machine should be lowest.
    pub priority: i32,
    /// Labels added to the node's own.
    pub labels: Vec<Label>,
    /// The SSH destination the hub keeps a reverse tunnel to, as `ssh` takes it: for
    /// example `user@mac-mini`, or a host of `~/.ssh/config`. Unset: no tunnel.
    pub ssh: Option<String>,
}

impl HubConfig {
    /// Parses and validates `qarig.toml`.
    pub fn from_toml_str(text: &str) -> Result<Self, ConfigError> {
        let config: Self = toml::from_str(text)?;
        config.validate()?;
        Ok(config)
    }

    /// Checks MCP server definitions and that agents refer to defined MCP servers.
    pub fn validate(&self) -> Result<(), ConfigError> {
        for (name, server) in &self.mcp {
            server.validate(name)?;
        }
        for (agent, def) in &self.agents {
            def.validate(agent)?;
            if let Some(server) = def.mcp.iter().find(|s| !self.mcp.contains_key(*s)) {
                return Err(DefinitionError::UnknownMcpServer {
                    agent: agent.to_string(),
                    server: server.clone(),
                }
                .into());
            }
        }
        for (name, node) in &self.nodes {
            // It becomes an argument of `ssh`: one that starts with `-` would be an option.
            if let Some(ssh) = &node.ssh
                && (ssh.is_empty()
                    || ssh.starts_with('-')
                    || ssh.contains(|c: char| c.is_whitespace() || c.is_control()))
            {
                return Err(ConfigError::Invalid(format!(
                    "`nodes.{name}.ssh` must be one SSH destination such as `user@mac-mini`: \
                     `{}`",
                    ssh.escape_debug()
                )));
            }
        }
        if self.hub.max_unfinished_jobs < self.hub.max_unfinished_jobs_per_task {
            return Err(ConfigError::Invalid(
                "`max_unfinished_jobs` must be at least `max_unfinished_jobs_per_task`".to_owned(),
            ));
        }
        if self.hub.api_port == self.hub.node_port {
            return Err(ConfigError::Invalid(
                "`api_port` and `node_port` must differ".to_owned(),
            ));
        }
        Ok(())
    }
}
