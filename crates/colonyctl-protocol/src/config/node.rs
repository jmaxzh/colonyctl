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
/// mcp_commands = ["C:/tools/mobile-mcp/mobile-mcp.exe", ["npx", "-y", "some-mcp"]]
///
/// [resources.phone]
/// description = "Android test phone"
/// probe = ["adb", "get-state"]
///
/// [runtimes.codex]
/// executable = "C:/tools/codex/codex.exe"
///
/// [runtimes.claude-code]
/// executable = "C:/Users/me/.local/bin/claude.exe"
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
    /// `[runtimes.claude-code]`.
    #[serde(rename = "claude-code")]
    pub claude_code: ClaudeCodeSettings,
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

/// `[runtimes.claude-code]`: how the node finds Claude Code.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct ClaudeCodeSettings {
    /// The `claude` executable to run (an absolute path). Unset (the default), the node runs
    /// the newest `claude` it finds on `PATH` (on Windows `claude.exe` before `claude.cmd`),
    /// in the native installer's `~/.local/bin` or in npm's global directory. The copy
    /// bundled inside Claude's desktop app is never picked by itself.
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
    /// MCP server commands jobs may start, compared with the definition's `command` (and
    /// `args`) as written: a string allows the command with any arguments, an array
    /// allows its first element as the command when the arguments start with the rest
    /// ([`McpCommandRule`]). MCP servers run outside the agent's sandbox: allowing a
    /// launcher such as `npx`, `uvx`, `node`, `python` or a shell with any arguments
    /// allows any code it can start, whatever `max_permissions` says. Prefer absolute
    /// paths of specific servers, or a launcher with the arguments that name the server
    /// (`["npx", "-y", "some-mcp"]`).
    pub mcp_commands: Vec<McpCommandRule>,
    /// URL prefixes of the MCP servers (streamable HTTP) jobs may use. Empty (the default)
    /// allows none.
    pub mcp_urls: Vec<String>,
    /// Names of the `${node:NAME}` secrets MCP server definitions may refer to. Empty (the
    /// default) allows none.
    pub mcp_secrets: Vec<String>,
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

    /// Whether an MCP server with this `command` may be started with any arguments: a
    /// string entry equal to it (compared as written). Array entries do not count; see
    /// [`NodePolicy::allows_mcp_server`].
    pub fn allows_mcp_command(&self, command: &str) -> bool {
        self.mcp_commands
            .iter()
            .any(|allowed| matches!(allowed, McpCommandRule::Command(c) if c == command))
    }

    /// Whether an MCP server with this `command` and `args` may be started: some entry
    /// allows it ([`McpCommandRule::allows`]).
    pub fn allows_mcp_server(&self, command: &str, args: &[String]) -> bool {
        self.mcp_commands
            .iter()
            .any(|allowed| allowed.allows(command, args))
    }

    /// Whether directory workspaces are allowed at all. The containment check itself
    /// needs the file system (`colonyctl_platform::paths`).
    pub fn allows_directory_workspaces(&self) -> bool {
        !self.workspace_roots.is_empty()
    }
}

/// An entry of `[policy] mcp_commands` (and of `node_info.mcpCommands`).
///
/// ```toml
/// mcp_commands = ["uvx", ["npx", "-y", "some-mcp"]]
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum McpCommandRule {
    /// A command, allowed with any arguments.
    Command(String),
    /// A command followed by the arguments every allowed invocation starts with.
    Prefix(Vec<String>),
}

impl McpCommandRule {
    /// Whether the entry allows starting `command` with `args`. Compared as written: a
    /// [`McpCommandRule::Command`] when it equals `command`; a [`McpCommandRule::Prefix`]
    /// when its first element equals `command` and `args` start with the rest. An empty
    /// prefix entry allows nothing.
    pub fn allows(&self, command: &str, args: &[String]) -> bool {
        match self {
            Self::Command(allowed) => allowed == command,
            Self::Prefix(entry) => match entry.split_first() {
                Some((allowed, prefix)) => allowed == command && args.starts_with(prefix),
                None => false,
            },
        }
    }

    /// The command the entry names, if any.
    pub fn command(&self) -> Option<&str> {
        match self {
            Self::Command(command) => Some(command),
            Self::Prefix(entry) => entry.first().map(String::as_str),
        }
    }
}

impl From<&str> for McpCommandRule {
    fn from(command: &str) -> Self {
        Self::Command(command.to_owned())
    }
}

impl From<String> for McpCommandRule {
    fn from(command: String) -> Self {
        Self::Command(command)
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
        for (key, executable) in [
            ("codex", &self.runtimes.codex.executable),
            ("claude-code", &self.runtimes.claude_code.executable),
        ] {
            if let Some(executable) = executable.as_ref().filter(|path| !path.is_absolute()) {
                return Err(ConfigError::Invalid(format!(
                    "`runtimes.{key}.executable` must be an absolute path: `{}`",
                    executable.display()
                )));
            }
        }
        if self.policy.mcp_commands.iter().any(|entry| {
            matches!(entry, McpCommandRule::Prefix(parts) if parts.is_empty())
                || entry.command().is_some_and(str::is_empty)
        }) {
            return Err(ConfigError::Invalid(
                "`policy.mcp_commands` entries must name a program".to_owned(),
            ));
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
