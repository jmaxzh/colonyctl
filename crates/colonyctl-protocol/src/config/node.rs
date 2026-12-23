use std::collections::BTreeMap;
use std::path::PathBuf;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::ConfigError;
use crate::domain::{Permissions, RuntimeId};
use crate::ids::{Label, ResourceName};

/// `node.toml`: what a node's owner allows and offers. Requests the node cannot honour
/// are refused, never approximated (ADR 0014).
///
/// ```toml
/// [node]
/// max_parallel = 2
///
/// [policy]
/// allowed_runtimes = ["codex"]
/// max_permissions = "workspace-write"
/// workspace_roots = ["C:/work/repos"]
/// mcp_commands = ["C:/tools/mobile-mcp/mobile-mcp.exe"]
///
/// [resources.phone]
/// description = "Android test phone"
/// probe = ["adb", "get-state"]
///
/// [runtimes.codex]
/// executable = "C:/tools/codex/codex.exe"
/// ```
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct NodeConfig {
    /// Node settings.
    #[serde(default)]
    pub node: NodeSection,
    /// What the owner allows.
    #[serde(default)]
    pub policy: NodePolicy,
    /// Exclusive resources by name.
    #[serde(default)]
    pub resources: BTreeMap<ResourceName, ResourceDef>,
    /// Settings of individual runtimes.
    #[serde(default)]
    pub runtimes: RuntimeSettings,
}

/// `[runtimes]`: settings of individual runtimes.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct RuntimeSettings {
    /// `[runtimes.codex]`.
    pub codex: CodexSettings,
}

/// `[runtimes.codex]`: how the node finds Codex.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct CodexSettings {
    /// The Codex executable to run (an absolute path). Unset (the default), the node runs
    /// the newest Codex it finds where the user's Codex is installed (on Windows inside
    /// the Codex app package, on macOS bundled with the app, otherwise on `PATH`).
    pub executable: Option<PathBuf>,
}

/// `[node]`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct NodeSection {
    /// The hub's node protocol endpoint, usually through an SSH reverse tunnel.
    pub hub_url: String,
    /// The file holding the node token (readable only by the user); defaults to
    /// `node-token` in the data directory.
    pub token_file: Option<PathBuf>,
    /// The data directory; defaults to `COLONYCTL_HOME` or the platform's data directory.
    pub data_dir: Option<PathBuf>,
    /// How many attempts run at once.
    pub max_parallel: u32,
    /// Where git worktrees for jobs are created; defaults to `worktrees` in the data
    /// directory.
    pub worktree_root: Option<PathBuf>,
    /// Labels for scheduling.
    pub labels: Vec<Label>,
    /// The most bytes of unacknowledged events the outbox keeps. Above it, telemetry
    /// events are replaced by `dropped` markers and then output text is cut; lifecycle
    /// events are never dropped.
    pub max_outbox_bytes: u64,
    /// The free space the data directory's disk must keep. Below it, the node rejects new
    /// attempts with `disk_full` and reduces its backlog as above.
    pub min_free_disk_bytes: u64,
}

impl Default for NodeSection {
    fn default() -> Self {
        Self {
            hub_url: format!(
                "ws://127.0.0.1:{}{}",
                crate::node::DEFAULT_NODE_PORT,
                crate::node::NODE_WS_PATH
            ),
            token_file: None,
            data_dir: None,
            max_parallel: 1,
            worktree_root: None,
            labels: Vec::new(),
            max_outbox_bytes: 256 * 1024 * 1024,
            min_free_disk_bytes: 1024 * 1024 * 1024,
        }
    }
}

/// `[policy]`. Everything defaults to the most restrictive value: no runtimes, read-only,
/// no directory workspaces, no MCP commands, no inline definitions. `colonyctl init`
/// writes a starting file.
///
/// The node checks every `start_job` against this policy using the definition's content
/// only. A hub that holds the node's key can send any definition, so the policy is what
/// bounds such a hub; `accept_inline_definitions` only matters for an honest hub, which
/// marks inline definitions as such.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct NodePolicy {
    /// Runtimes jobs may use.
    pub allowed_runtimes: Vec<RuntimeId>,
    /// The highest permission level a job may have. It bounds the agent's own sandbox;
    /// MCP servers started for the job run outside it (see `mcp_commands`).
    pub max_permissions: Permissions,
    /// Directories under which directory workspaces are allowed. Empty (the default)
    /// allows none; `worktree_root` is always allowed for git worktrees. The node resolves
    /// the requested path (symbolic links, junctions, case on Windows and macOS) and
    /// refuses it with `policy_denied` unless it lies under one of these roots and does
    /// not overlap the node's data directory, colonyctl's configuration or a runtime's
    /// configuration and credential directories (`~/.codex`, `~/.claude`).
    pub workspace_roots: Vec<PathBuf>,
    /// MCP server commands jobs may start, compared with the definition's `command` as
    /// written. MCP servers run outside the agent's sandbox: allowing a launcher such as
    /// `npx`, `uvx`, `node`, `python` or a shell allows any code it can start, whatever
    /// `max_permissions` says. Prefer absolute paths of specific servers. (M1b, together
    /// with per-job MCP servers, adds entries with an argument prefix and allow-lists for
    /// MCP server URLs and secret names, all empty by default.)
    pub mcp_commands: Vec<String>,
    /// Whether inline (unnamed) agent definitions are accepted. Only effective with an
    /// honest hub (see above).
    pub accept_inline_definitions: bool,
}

impl NodePolicy {
    /// Whether `runtime` is allowed.
    pub fn allows_runtime(&self, runtime: &RuntimeId) -> bool {
        self.allowed_runtimes.contains(runtime)
    }

    /// Whether `permissions` is within the maximum.
    pub fn allows_permissions(&self, permissions: Permissions) -> bool {
        permissions.within(self.max_permissions)
    }

    /// Whether an MCP server with this `command` may be started (compared as written).
    pub fn allows_mcp_command(&self, command: &str) -> bool {
        self.mcp_commands.iter().any(|allowed| allowed == command)
    }

    /// Whether directory workspaces are allowed at all. The containment check itself
    /// needs the file system (`colonyctl_platform::paths`).
    pub fn allows_directory_workspaces(&self) -> bool {
        !self.workspace_roots.is_empty()
    }
}

/// `[resources.<name>]`: an exclusive resource.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ResourceDef {
    /// A description for people.
    #[serde(default)]
    pub description: Option<String>,
    /// A command (program and arguments, no shell) that checks the resource: exit code 0
    /// means present and free, 1 present but in use outside colonyctl, anything else
    /// missing. Its first output line is shown as detail. Without a probe the resource is
    /// always considered present.
    #[serde(default)]
    pub probe: Option<Vec<String>>,
    /// A command run before a job takes the resource; a non-zero exit rejects the job
    /// with `resource_busy`.
    #[serde(default)]
    pub pre_use: Option<Vec<String>>,
    /// How long `probe` and `pre_use` may run, in seconds.
    #[serde(default = "default_probe_timeout_s")]
    pub probe_timeout_s: u32,
}

fn default_probe_timeout_s() -> u32 {
    10
}

impl NodeConfig {
    /// Parses and validates `node.toml`.
    pub fn from_toml_str(text: &str) -> Result<Self, ConfigError> {
        let config: Self = toml::from_str(text)?;
        config.validate()?;
        Ok(config)
    }

    /// Checks values that the types cannot.
    pub fn validate(&self) -> Result<(), ConfigError> {
        if let Some(root) = self
            .policy
            .workspace_roots
            .iter()
            .find(|r| !r.is_absolute())
        {
            return Err(ConfigError::Invalid(format!(
                "`policy.workspace_roots` entries must be absolute paths: `{}`",
                root.display()
            )));
        }
        if let Some(executable) = self
            .runtimes
            .codex
            .executable
            .as_ref()
            .filter(|path| !path.is_absolute())
        {
            return Err(ConfigError::Invalid(format!(
                "`runtimes.codex.executable` must be an absolute path: `{}`",
                executable.display()
            )));
        }
        if self.node.max_parallel == 0 {
            return Err(ConfigError::Invalid(
                "`node.max_parallel` must be at least 1".to_owned(),
            ));
        }
        for (name, resource) in &self.resources {
            for (key, command) in [("probe", &resource.probe), ("pre_use", &resource.pre_use)] {
                if command.as_ref().is_some_and(Vec::is_empty) {
                    return Err(ConfigError::Invalid(format!(
                        "`resources.{name}.{key}` must name a program"
                    )));
                }
            }
        }
        Ok(())
    }
}
