use std::collections::BTreeMap;
use std::path::PathBuf;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::ConfigError;
use crate::domain::{Permissions, RuntimeId, SnapshotMcpServer, node_secret_refs};
use crate::ids::{Label, RepoName, ResourceName};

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
/// mcp_urls = ["https://mcp.example.com/"]
/// mcp_secrets = ["MOBILE_TOKEN"]
///
/// [resources.phone]
/// description = "Android test phone"
/// probe = ["adb", "get-state"]
///
/// [repos.my-app]
/// path = "C:/work/my-app"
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
    /// Repositories jobs may name in their workspace, by name.
    #[serde(default)]
    pub repos: BTreeMap<RepoName, RepoDef>,
    /// Settings of individual runtimes.
    #[serde(default)]
    pub runtimes: RuntimeSettings,
}

/// `[repos.<name>]`: a git repository on this machine. Jobs name it instead of a path
/// (`git_worktree` and `repository` workspaces), so give one repository the same name on
/// every node. Its checkout is allowed as a workspace without being listed in
/// `workspace_roots`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RepoDef {
    /// The repository's checkout (an absolute path). The node fetches in it and creates
    /// worktrees from it, and otherwise leaves it as it is; a job with a `repository`
    /// workspace runs in it.
    pub path: PathBuf,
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
    /// The data directory; defaults to `QARIG_HOME` or the platform's data directory.
    pub data_dir: Option<PathBuf>,
    /// How many attempts run at once.
    pub max_parallel: u32,
    /// Where git worktrees for jobs are created (an absolute path); defaults to
    /// `worktrees` in the data directory. Allowed as a workspace without being listed in
    /// `workspace_roots`.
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
    /// Whether the node receives its agents' OpenTelemetry: on `127.0.0.1`, with one
    /// random endpoint per attempt that the runtime points the agent at (Codex: its OTLP
    /// exporters; Claude Code: its OpenTelemetry variables). `false`: no endpoint; Codex's
    /// exporters stay off, as in M1a, and Claude Code gets no OpenTelemetry variables of
    /// qarig's, so its telemetry follows the user's own Claude Code settings.
    pub telemetry: bool,
    /// How many days a job directory is kept after its job ended, once its files are
    /// uploaded. One with files the hub never took is kept for 14 days, or this long if
    /// that is longer. `0` keeps them for good.
    pub keep_job_dirs_days: u32,
    /// How many days a worktree qarig created is kept after the last job that used it
    /// ended. One with uncommitted or untracked files, or with a commit no branch or remote
    /// has, is kept however old it is. `0` keeps them all.
    pub keep_worktrees_days: u32,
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
            telemetry: true,
            keep_job_dirs_days: 7,
            keep_worktrees_days: 7,
        }
    }
}

/// `[policy]`. Everything defaults to the most restrictive value: no runtimes, read-only,
/// no directory workspaces, no MCP commands, no inline definitions. `qarig init`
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
    /// not overlap the node's data directory, qarig's configuration or a runtime's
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
    /// URL prefixes of the MCP servers (streamable HTTP) jobs may use, compared after
    /// parsing ([`mcp_url_allowed`]). Empty (the default) allows none.
    pub mcp_urls: Vec<String>,
    /// Names of the `${node:NAME}` secrets MCP server definitions may refer to in `env`
    /// and `headers`. Empty (the default) allows none.
    pub mcp_secrets: Vec<String>,
    /// Whether inline (unnamed) agent definitions are accepted. Only effective with an
    /// honest hub (see above).
    pub accept_inline_definitions: bool,
    /// Whether agents that set `user_plugins` may run: with every plugin and MCP server of
    /// this machine's own Codex configuration, whatever `mcp_commands` and `mcp_urls` say.
    /// Codex cannot be limited to some of them. ChatGPT apps stay switched off.
    pub allow_user_plugins: bool,
    /// Whether commands may run without an agent (`qarig run`). They run as the machine's user,
    /// without a sandbox and whatever `max_permissions` says. `false` when it is missing;
    /// `qarig init` writes `true`. On the hub's own machine it does nothing without
    /// `allow_commands_on_hub`.
    pub allow_commands: bool,
    /// The same for the hub's own machine, which keeps the token that controls every machine.
    pub allow_commands_on_hub: bool,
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

    /// Whether a streamable HTTP MCP server at `url` may be used: it lies under one of
    /// `mcp_urls` ([`mcp_url_allowed`]).
    pub fn allows_mcp_url(&self, url: &str) -> bool {
        mcp_url_allowed(&self.mcp_urls, url)
    }

    /// Whether MCP server definitions may refer to the secret `name` (`mcp_secrets`).
    pub fn allows_mcp_secret(&self, name: &str) -> bool {
        self.mcp_secrets.iter().any(|allowed| allowed == name)
    }

    /// Everything about one MCP server this policy does not allow, in the order command
    /// or URL, then secrets by name; empty when it allows the server.
    pub fn mcp_refusals(&self, server: &SnapshotMcpServer) -> Vec<McpRefusal> {
        let mut refusals = Vec::new();
        if let Some(command) = &server.command
            && !self.allows_mcp_server(command, &server.args)
        {
            refusals.push(McpRefusal::Command {
                command: command.clone(),
                args: server.args.clone(),
            });
        }
        if let Some(url) = &server.url
            && !self.allows_mcp_url(url)
        {
            refusals.push(McpRefusal::Url(url.clone()));
        }
        for name in server.secret_names() {
            if !self.allows_mcp_secret(name) {
                refusals.push(McpRefusal::Secret(name.to_owned()));
            }
        }
        refusals
    }

    /// Whether directory workspaces are allowed at all. The containment check itself
    /// needs the file system (`qarig_platform::paths`).
    pub fn allows_directory_workspaces(&self) -> bool {
        !self.workspace_roots.is_empty()
    }
}

/// Whether the URL of a streamable HTTP MCP server lies under one of `prefixes`
/// (`[policy] mcp_urls`, `node_info.mcpUrls`). Both are parsed and compared part by part,
/// so a URL that merely starts with the same text (`https://good.example.com.evil.example`,
/// `https://good.example.com@evil.example`) is not under `https://good.example.com/`:
/// scheme, user name, password, host and port (with the scheme's default) must be equal,
/// and the URL's path must equal the prefix's path or continue it after a `/` (`/api`
/// allows `/api` and `/api/x`, not `/apix`). Dot segments and the case of scheme and host
/// are normalised first; the query is not compared. A prefix that is not an `http` or
/// `https` URL allows nothing, and so does an unparsable URL.
pub fn mcp_url_allowed(prefixes: &[String], url: &str) -> bool {
    let Ok(url) = url::Url::parse(url) else {
        return false;
    };
    prefixes
        .iter()
        .filter_map(|prefix| url::Url::parse(prefix).ok())
        .any(|prefix| url_under(&url, &prefix))
}

fn url_under(url: &url::Url, prefix: &url::Url) -> bool {
    if !matches!(prefix.scheme(), "http" | "https") {
        return false;
    }
    let (path, root) = (url.path(), prefix.path());
    url.scheme() == prefix.scheme()
        && url.username() == prefix.username()
        && url.password() == prefix.password()
        && url.host().is_some()
        && url.host() == prefix.host()
        && url.port_or_known_default() == prefix.port_or_known_default()
        && (path == root
            || path
                .strip_prefix(root)
                .is_some_and(|rest| root.ends_with('/') || rest.starts_with('/')))
}

/// Something a node's policy does not allow about an MCP server
/// ([`NodePolicy::mcp_refusals`]).
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum McpRefusal {
    /// The command with its arguments is under no `mcp_commands` entry.
    Command {
        /// The command.
        command: String,
        /// Its arguments.
        args: Vec<String>,
    },
    /// The URL is under no `mcp_urls` prefix.
    Url(String),
    /// A `${node:NAME}` secret that `mcp_secrets` does not list.
    Secret(String),
}

impl McpRefusal {
    /// The `[policy]` key whose list would allow it.
    pub fn policy_key(&self) -> &'static str {
        match self {
            Self::Command { .. } => "mcp_commands",
            Self::Url(_) => "mcp_urls",
            Self::Secret(_) => "mcp_secrets",
        }
    }

    /// The narrowest entry of that list that would allow it, written as TOML: the command
    /// with its arguments as a prefix (`["npx", "-y", "some-mcp"]`, or `"uvx"` without
    /// arguments), the URL, or the secret's name.
    pub fn entry(&self) -> String {
        let quote = |text: &str| serde_json::Value::from(text).to_string();
        match self {
            Self::Command { command, args } if args.is_empty() => quote(command),
            Self::Command { command, args } => {
                let parts: Vec<String> = std::iter::once(command)
                    .chain(args)
                    .map(|part| quote(part))
                    .collect();
                format!("[{}]", parts.join(", "))
            }
            Self::Url(url) => quote(url),
            Self::Secret(name) => quote(name),
        }
    }
}

impl std::fmt::Display for McpRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Command { command, .. } => write!(f, "command `{command}` with its arguments"),
            Self::Url(url) => write!(f, "URL `{url}`"),
            Self::Secret(name) => write!(f, "secret `{name}`"),
        }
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
    /// means present and free, 1 present but in use outside qarig, anything else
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
    /// Whether this is the machine's own desktop: no job gets it while the screen is locked,
    /// and the screen stays on while a job has it. Unset: only the resource named `screen` is.
    #[serde(default)]
    pub desktop: Option<bool>,
}

impl ResourceDef {
    /// Whether the resource, declared as `name`, is the machine's own desktop.
    pub fn is_desktop(&self, name: &ResourceName) -> bool {
        self.desktop.unwrap_or(name.as_str() == "screen")
    }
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
        if let Some(root) = self
            .node
            .worktree_root
            .as_ref()
            .filter(|r| !r.is_absolute())
        {
            return Err(ConfigError::Invalid(format!(
                "`node.worktree_root` must be an absolute path: `{}`",
                root.display()
            )));
        }
        if let Some((name, repo)) = self.repos.iter().find(|(_, r)| !r.path.is_absolute()) {
            return Err(ConfigError::Invalid(format!(
                "`repos.{name}.path` must be an absolute path: `{}`",
                repo.path.display()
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
        for prefix in &self.policy.mcp_urls {
            let usable = url::Url::parse(prefix).is_ok_and(|url| {
                matches!(url.scheme(), "http" | "https")
                    && url.host().is_some()
                    && url.query().is_none()
                    && url.fragment().is_none()
            });
            if !usable {
                return Err(ConfigError::Invalid(format!(
                    "`policy.mcp_urls` entries must be http or https URLs without query or \
                     fragment: `{prefix}`"
                )));
            }
        }
        for name in &self.policy.mcp_secrets {
            let reference = format!("{}{name}}}", crate::domain::NODE_SECRET_PREFIX);
            if !node_secret_refs(&reference).is_ok_and(|names| names == [name.as_str()]) {
                return Err(ConfigError::Invalid(format!(
                    "`policy.mcp_secrets` entries must be secret names (letters, digits and \
                     `_`, not starting with a digit): `{name}`"
                )));
            }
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
