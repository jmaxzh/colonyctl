//! What the node's owner allows (`node.toml`), checked on every `start_job` using the
//! definition snapshot's content only (`docs/protocol.md` §8.2, §10): a hub that holds
//! the node's key can send anything, so the policy is what bounds it.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use qarig_platform::paths;
use qarig_protocol::config::{NodeConfig, ResourceDef};
use qarig_protocol::domain::{AgentDefSnapshot, Permissions, Platform, RuntimeId, WorkspaceSpec};
use qarig_protocol::ids::ResourceName;
use qarig_protocol::node::{RejectReason, ResourceState};
use tokio::process::Command;

/// Why an attempt is refused while it is being prepared.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Rejection {
    /// The reason code.
    pub reason: RejectReason,
    /// Details for people.
    pub detail: String,
}

impl Rejection {
    pub fn new(reason: RejectReason, detail: impl Into<String>) -> Self {
        Self {
            reason,
            detail: detail.into(),
        }
    }
}

/// Checks the definition against the policy: runtime, permission level, inline
/// definitions, MCP servers (command and arguments, URL, the secrets they refer to) and
/// the required platform.
pub(crate) fn check_definition(
    config: &NodeConfig,
    agent: &AgentDefSnapshot,
    commands: bool,
) -> Result<(), Rejection> {
    let policy = &config.policy;
    let definition = &agent.definition;
    if definition.runtime == RuntimeId::Command {
        // No agent whose permissions could be limited: whether commands run is decided apart.
        return if commands {
            Ok(())
        } else {
            Err(Rejection::new(
                RejectReason::PolicyDenied,
                "commands are not allowed on this node (`[policy] allow_commands`)",
            ))
        };
    }
    if !policy.allows_runtime(&definition.runtime) {
        return Err(Rejection::new(
            RejectReason::PolicyDenied,
            format!(
                "runtime `{}` is not allowed on this node",
                definition.runtime
            ),
        ));
    }
    if !policy.allows_permissions(definition.permissions) {
        return Err(Rejection::new(
            RejectReason::PolicyDenied,
            format!(
                "permissions `{}` exceed this node's maximum `{}`",
                permissions_name(definition.permissions),
                permissions_name(policy.max_permissions)
            ),
        ));
    }
    if definition.user_plugins && !policy.allow_user_plugins {
        return Err(Rejection::new(
            RejectReason::PolicyDenied,
            "agents with `user_plugins` are not allowed on this node (`[policy] allow_user_plugins`)",
        ));
    }
    // The hub's configuration says so already; a hub can send anything.
    if definition.user_plugins
        && (definition.runtime != RuntimeId::Codex
            || definition.permissions != Permissions::FullAccess)
    {
        return Err(Rejection::new(
            RejectReason::UnsupportedOption,
            "`user_plugins` needs the runtime `codex` and the permissions `full-access`",
        ));
    }
    if agent.inline && !policy.accept_inline_definitions {
        return Err(Rejection::new(
            RejectReason::PolicyDenied,
            "inline agent definitions are not accepted on this node",
        ));
    }
    for (name, server) in &definition.mcp {
        // The command with its arguments, the URL, every secret it refers to.
        if let Some(refusal) = policy.mcp_refusals(server).first() {
            return Err(Rejection::new(
                RejectReason::PolicyDenied,
                format!(
                    "MCP server `{name}`: {refusal} is not allowed on this node (`[policy] {}`)",
                    refusal.policy_key()
                ),
            ));
        }
    }
    if let Some(platform) = definition.requires.platform
        && Some(platform) != Platform::current()
    {
        return Err(Rejection::new(
            RejectReason::ResourceMissing,
            format!(
                "the definition requires platform `{}`",
                platform_name(platform)
            ),
        ));
    }
    Ok(())
}

fn permissions_name(permissions: qarig_protocol::domain::Permissions) -> String {
    serde_json::to_value(permissions)
        .ok()
        .and_then(|v| v.as_str().map(str::to_owned))
        .unwrap_or_default()
}

fn platform_name(platform: Platform) -> String {
    serde_json::to_value(platform)
        .ok()
        .and_then(|v| v.as_str().map(str::to_owned))
        .unwrap_or_default()
}

/// Directories no workspace may overlap: the node's data directory, qarig's data
/// directory (its configuration) and the runtimes' configuration and credentials.
fn protected_dirs(node_dir: &Path) -> Vec<PathBuf> {
    let mut dirs = vec![node_dir.to_path_buf()];
    if let Some(parent) = node_dir.parent()
        && node_dir.file_name() == Some(crate::layout::NODE_DIR_NAME.as_ref())
    {
        dirs.push(parent.to_path_buf());
    }
    let home = std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
        .filter(|h| !h.is_empty())
        .map(PathBuf::from);
    if let Some(home) = home {
        dirs.push(home.join(".codex"));
        dirs.push(home.join(".claude"));
    }
    for variable in ["CODEX_HOME", "CLAUDE_CONFIG_DIR"] {
        if let Some(dir) = std::env::var_os(variable).filter(|dir| !dir.is_empty()) {
            dirs.push(PathBuf::from(dir));
        }
    }
    dirs
}

/// The directories workspaces may lie in: `[policy] workspace_roots`, the checkouts of
/// the registered repositories, and `worktree_root`.
pub(crate) fn workspace_roots<'a>(
    config: &'a NodeConfig,
    worktree_root: &'a Path,
) -> impl Iterator<Item = PathBuf> + 'a {
    config
        .policy
        .workspace_roots
        .iter()
        .chain(config.repos.values().map(|repo| &repo.path))
        .cloned()
        .chain(std::iter::once(worktree_root.to_path_buf()))
}

/// Whether `path` (resolved) overlaps a protected directory.
fn overlaps_protected(node_dir: &Path, path: &Path) -> bool {
    protected_dirs(node_dir)
        .iter()
        .any(|protected| paths::resolve(protected).is_ok_and(|p| paths::overlaps(path, &p)))
}

/// Whether the file at `path` (resolved) lies where qarig or an agent keeps its configuration
/// and credentials. The jobs' worktrees do not count, wherever they are.
pub(crate) fn is_protected(node_dir: &Path, worktree_root: &Path, path: &Path) -> bool {
    let in_worktrees =
        paths::resolve(worktree_root).is_ok_and(|root| paths::is_within(path, &root));
    !in_worktrees && overlaps_protected(node_dir, path)
}

/// Refuses a new worktree at `path` (resolved) in a directory qarig or an agent keeps
/// its configuration in, except in `worktrees/` of the node's data directory.
pub(crate) fn check_worktree_place(node_dir: &Path, path: &Path) -> Result<(), Rejection> {
    let own = paths::resolve(&node_dir.join(crate::layout::WORKTREES_DIR_NAME));
    if own.is_ok_and(|own| paths::is_within(path, &own)) || !overlaps_protected(node_dir, path) {
        return Ok(());
    }
    Err(Rejection::new(
        RejectReason::PolicyDenied,
        format!(
            "the worktree root of `{}` overlaps a directory qarig or an agent keeps its \
             configuration in",
            path.display()
        ),
    ))
}

/// The working directory for a workspace that exists already: a directory under one of the
/// [`workspace_roots`], or the checkout of a registered repository; resolved (links,
/// junctions, case), not overlapping protected directories, and existing. `in_worktree`
/// says that the directory lies in a worktree the node recorded and an agent used: such a
/// one may lie in the node's data directory.
pub(crate) fn resolve_workspace(
    config: &NodeConfig,
    node_dir: &Path,
    worktree_root: &Path,
    workspace: &WorkspaceSpec,
    in_worktree: bool,
) -> Result<PathBuf, Rejection> {
    let path = match workspace {
        WorkspaceSpec::Directory { path } => PathBuf::from(path),
        WorkspaceSpec::Repository { repo } => crate::repos::registered(config, repo)?,
        _ => {
            return Err(Rejection::new(
                RejectReason::UnsupportedOption,
                "unknown workspace kind",
            ));
        }
    };
    let denied = |detail: String| Rejection::new(RejectReason::PolicyDenied, detail);
    let resolved = paths::resolve(&path)
        .map_err(|e| denied(format!("workspace `{}`: {e}", path.display())))?;
    let inside = workspace_roots(config, worktree_root)
        .any(|root| paths::resolve(&root).is_ok_and(|root| paths::is_within(&resolved, &root)));
    if !inside {
        return Err(denied(format!(
            "workspace `{}` is not under one of this node's workspace roots",
            path.display()
        )));
    }
    let gone = !in_worktree
        && resolved.symlink_metadata().is_err()
        && paths::resolve(worktree_root).is_ok_and(|root| paths::is_within(&resolved, &root));
    if gone {
        return Err(Rejection::new(
            RejectReason::WorkspaceUnavailable,
            format!("worktree `{}` does not exist any more", path.display()),
        ));
    }
    if !in_worktree && overlaps_protected(node_dir, &resolved) {
        return Err(denied(format!(
            "workspace `{}` overlaps a directory qarig or an agent keeps its configuration in",
            path.display()
        )));
    }
    if !resolved.is_dir() {
        return Err(Rejection::new(
            RejectReason::WorkspaceUnavailable,
            format!(
                "workspace `{}` is not an existing directory",
                path.display()
            ),
        ));
    }
    working_dir_for_programs(&resolved).ok_or_else(|| {
        Rejection::new(
            RejectReason::WorkspaceUnavailable,
            format!(
                "workspace `{}` cannot be the working directory of the agent's programs: \
                 its path is too long or has no plain form",
                path.display()
            ),
        )
    })
}

/// The longest working directory, in UTF-16 units, Windows programs accept without long
/// path support (`SetCurrentDirectory`: `MAX_PATH` - 2, including a trailing `\`).
#[cfg(windows)]
const MAX_WORKING_DIR_UNITS: usize = 257;

/// The form of a checked workspace that the agent and the programs it runs get as their
/// working directory, or `None` if there is none. The containment check above uses the
/// resolved (on Windows `\\?\`-prefixed) form; programs compare paths lexically, and
/// `cmd.exe` refuses a `\\?\` working directory (it falls back to `C:\Windows`).
pub(crate) fn working_dir_for_programs(resolved: &Path) -> Option<PathBuf> {
    let plain = paths::plain(resolved);
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        let text = plain.as_os_str();
        if text.to_string_lossy().starts_with(r"\\?\")
            || text.encode_wide().count() > MAX_WORKING_DIR_UNITS
        {
            return None;
        }
    }
    Some(plain)
}

/// The result of a resource probe.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ProbeOutcome {
    pub state: ResourceState,
    pub detail: Option<String>,
}

/// Runs a probe or pre-use command (no shell) with the resource's timeout: exit code 0
/// means free, 1 in use outside qarig, anything else (also failing to start or
/// timing out) missing. The first output line is the detail.
pub(crate) async fn run_probe(def: &ResourceDef, command: &[String]) -> ProbeOutcome {
    let Some((program, args)) = command.split_first() else {
        return ProbeOutcome {
            state: ResourceState::Free,
            detail: None,
        };
    };
    let mut cmd = Command::new(program);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    let timeout = Duration::from_secs(u64::from(def.probe_timeout_s.max(1)));
    let output = match tokio::time::timeout(timeout, cmd.output()).await {
        Ok(Ok(output)) => output,
        Ok(Err(e)) => {
            return ProbeOutcome {
                state: ResourceState::Missing,
                detail: Some(format!("cannot run the probe: {e}")),
            };
        }
        Err(_) => {
            return ProbeOutcome {
                state: ResourceState::Missing,
                detail: Some("the probe timed out".to_owned()),
            };
        }
    };
    let detail = String::from_utf8_lossy(&output.stdout)
        .lines()
        .next()
        .map(|line| line.trim().chars().take(512).collect::<String>())
        .filter(|line| !line.is_empty());
    let state = match output.status.code() {
        Some(0) => ResourceState::Free,
        Some(1) => ResourceState::Busy,
        _ => ResourceState::Missing,
    };
    ProbeOutcome { state, detail }
}

/// Probes one declared resource (no probe: always present and free).
pub(crate) async fn probe_resource(def: &ResourceDef) -> ProbeOutcome {
    match &def.probe {
        Some(command) => run_probe(def, command).await,
        None => ProbeOutcome {
            state: ResourceState::Free,
            detail: None,
        },
    }
}

/// Re-probes the resources an attempt needs and runs their pre-use commands. `held`
/// are the resources other attempts on this node hold.
pub(crate) async fn take_resources(
    config: &NodeConfig,
    screen_locked: bool,
    wanted: &[ResourceName],
    held: &[ResourceName],
) -> Result<(), Rejection> {
    probe_resources(config, screen_locked, wanted, held, true).await
}

/// Probes the resources an attempt needs without taking them: before work that takes long
/// and would be for nothing.
pub(crate) async fn check_resources(
    config: &NodeConfig,
    screen_locked: bool,
    wanted: &[ResourceName],
    held: &[ResourceName],
) -> Result<(), Rejection> {
    probe_resources(config, screen_locked, wanted, held, false).await
}

async fn probe_resources(
    config: &NodeConfig,
    screen_locked: bool,
    wanted: &[ResourceName],
    held: &[ResourceName],
    take: bool,
) -> Result<(), Rejection> {
    for name in wanted {
        let Some(def) = config.resources.get(name) else {
            return Err(Rejection::new(
                RejectReason::ResourceMissing,
                format!("resource `{name}` is not declared on this node"),
            ));
        };
        if held.contains(name) {
            return Err(Rejection::new(
                RejectReason::ResourceBusy,
                format!("resource `{name}` is held by another attempt"),
            ));
        }
        // Locked since the last heartbeat.
        if screen_locked && def.is_desktop(name) {
            return Err(Rejection::new(
                RejectReason::ResourceBusy,
                format!(
                    "resource `{name}` is in use: {}",
                    crate::info::SCREEN_LOCKED
                ),
            ));
        }
        let probe = probe_resource(def).await;
        let detail = |what: &str| {
            format!(
                "resource `{name}` {what}{}",
                probe
                    .detail
                    .as_deref()
                    .map(|d| format!(": {d}"))
                    .unwrap_or_default()
            )
        };
        match probe.state {
            ResourceState::Free => {}
            ResourceState::Busy | ResourceState::Held => {
                return Err(Rejection::new(
                    RejectReason::ResourceBusy,
                    detail("is in use"),
                ));
            }
            _ => {
                return Err(Rejection::new(
                    RejectReason::ResourceMissing,
                    detail("is missing"),
                ));
            }
        }
        if let Some(pre_use) = def.pre_use.as_ref().filter(|_| take) {
            let outcome = run_probe(def, pre_use).await;
            if outcome.state != ResourceState::Free {
                return Err(Rejection::new(
                    RejectReason::ResourceBusy,
                    format!("resource `{name}`: the pre-use command failed"),
                ));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use qarig_protocol::domain::{
        Permissions, ResolvedAgentDef, RuntimeId, SnapshotMcpServer, SnapshotRequirements,
        VerdictMode,
    };
    use qarig_protocol::ids::AgentName;

    use super::*;

    fn snapshot(permissions: Permissions, command: Option<&str>) -> AgentDefSnapshot {
        snapshot_with_args(permissions, command, &[])
    }

    fn snapshot_with_args(
        permissions: Permissions,
        command: Option<&str>,
        args: &[&str],
    ) -> AgentDefSnapshot {
        let mut mcp = std::collections::BTreeMap::new();
        if let Some(command) = command {
            mcp.insert(
                "m".to_owned(),
                SnapshotMcpServer {
                    command: Some(command.to_owned()),
                    args: args.iter().map(|a| (*a).to_owned()).collect(),
                    ..SnapshotMcpServer::default()
                },
            );
        }
        let definition = ResolvedAgentDef {
            runtime: RuntimeId::Codex,
            model: None,
            effort: None,
            instructions: None,
            skills: vec![],
            mcp,
            permissions,
            requires: SnapshotRequirements::default(),
            verdict: VerdictMode::Off,
            user_plugins: false,
        };
        AgentDefSnapshot::new(AgentName::new("a"), false, definition)
            .unwrap_or_else(|e| panic!("{e}"))
    }

    fn config(root: &Path) -> NodeConfig {
        let mut config = NodeConfig::default();
        config.policy.allowed_runtimes = vec![RuntimeId::Codex];
        config.policy.max_permissions = Permissions::WorkspaceWrite;
        config.policy.workspace_roots = vec![root.to_path_buf()];
        config.policy.mcp_commands = vec!["ok-mcp".into()];
        config
    }

    #[test]
    fn definitions_are_bounded_by_the_policy() {
        let config = config(Path::new("/"));
        assert!(check_definition(&config, &snapshot(Permissions::ReadOnly, None), false).is_ok());
        let reason =
            |s: &AgentDefSnapshot| check_definition(&config, s, false).err().map(|r| r.reason);
        assert_eq!(
            reason(&snapshot(Permissions::FullAccess, None)),
            Some(RejectReason::PolicyDenied)
        );
        assert_eq!(
            reason(&snapshot(Permissions::ReadOnly, Some("npx"))),
            Some(RejectReason::PolicyDenied)
        );
        assert!(reason(&snapshot(Permissions::ReadOnly, Some("ok-mcp"))).is_none());
        let mut inline = snapshot(Permissions::ReadOnly, None);
        inline.inline = true;
        assert_eq!(reason(&inline), Some(RejectReason::PolicyDenied));
        let mut plugins = snapshot(Permissions::ReadOnly, None);
        plugins.definition.user_plugins = true;
        assert_eq!(reason(&plugins), Some(RejectReason::PolicyDenied));
        let mut allowing = config.clone();
        allowing.policy.allow_user_plugins = true;
        assert_eq!(
            check_definition(&allowing, &plugins, false)
                .err()
                .map(|r| r.reason),
            Some(RejectReason::UnsupportedOption),
            "only with `full-access`"
        );
        allowing.policy.max_permissions = Permissions::FullAccess;
        plugins.definition.permissions = Permissions::FullAccess;
        assert!(check_definition(&allowing, &plugins, false).is_ok());
        allowing.policy.allowed_runtimes = vec![RuntimeId::ClaudeCode];
        plugins.definition.runtime = RuntimeId::ClaudeCode;
        assert_eq!(
            check_definition(&allowing, &plugins, false)
                .err()
                .map(|r| r.reason),
            Some(RejectReason::UnsupportedOption),
            "only Codex"
        );
        let mut no_codex = config.clone();
        no_codex.policy.allowed_runtimes.clear();
        assert_eq!(
            check_definition(&no_codex, &snapshot(Permissions::ReadOnly, None), false)
                .err()
                .map(|r| r.reason),
            Some(RejectReason::PolicyDenied)
        );
    }

    /// A string entry allows the command with any arguments (M1a), an array entry only
    /// with its argument prefix.
    #[test]
    fn mcp_commands_with_an_argument_prefix() {
        use qarig_protocol::config::McpCommandRule;
        let mut config = config(Path::new("/"));
        config.policy.mcp_commands.push(McpCommandRule::Prefix(vec![
            "npx".into(),
            "-y".into(),
            "some-mcp".into(),
        ]));
        let reason = |command: &str, args: &[&str]| {
            check_definition(
                &config,
                &snapshot_with_args(Permissions::ReadOnly, Some(command), args),
                false,
            )
            .err()
            .map(|r| r.reason)
        };
        assert_eq!(reason("ok-mcp", &["--any", "thing"]), None);
        assert_eq!(reason("npx", &["-y", "some-mcp", "--port", "1"]), None);
        assert_eq!(
            reason("npx", &["-y", "other-mcp"]),
            Some(RejectReason::PolicyDenied)
        );
        assert_eq!(reason("npx", &[]), Some(RejectReason::PolicyDenied));
    }

    /// A URL server must lie under `mcp_urls` and every secret be listed in
    /// `mcp_secrets`; both are empty by default, so neither is allowed until the owner
    /// lists them.
    #[test]
    fn mcp_urls_and_secrets_must_be_listed() {
        let with = |server: SnapshotMcpServer| {
            let mut snapshot = snapshot(Permissions::ReadOnly, None);
            snapshot.definition.mcp.insert("issues".into(), server);
            snapshot
        };
        let remote = with(SnapshotMcpServer {
            url: Some("https://issues.example.com/mcp".into()),
            headers: std::collections::BTreeMap::from([(
                "Authorization".into(),
                "Bearer ${node:ISSUES_TOKEN}".into(),
            )]),
            ..SnapshotMcpServer::default()
        });
        let mut config = config(Path::new("/"));
        let detail = |config: &NodeConfig| {
            check_definition(config, &remote, false)
                .err()
                .map(|r| (r.reason, r.detail))
        };
        let (reason, text) = detail(&config).unwrap_or_else(|| panic!("allowed"));
        assert_eq!(reason, RejectReason::PolicyDenied);
        assert!(
            text.contains("URL `https://issues.example.com/mcp`")
                && text.contains("`[policy] mcp_urls`"),
            "{text}"
        );
        // A prefix that is only the same text does not count.
        config.policy.mcp_urls = vec!["https://issues.example.com.evil.example/".into()];
        assert!(detail(&config).is_some());
        config.policy.mcp_urls = vec!["https://issues.example.com/".into()];
        let (_, text) = detail(&config).unwrap_or_else(|| panic!("allowed"));
        assert!(
            text.contains("secret `ISSUES_TOKEN`") && text.contains("`[policy] mcp_secrets`"),
            "{text}"
        );
        config.policy.mcp_secrets = vec!["ISSUES_TOKEN".into()];
        assert_eq!(detail(&config), None);

        // Secrets of stdio servers too.
        let local = with(SnapshotMcpServer {
            command: Some("ok-mcp".into()),
            env: std::collections::BTreeMap::from([(
                "TOKEN".into(),
                "${node:MOBILE_TOKEN}".into(),
            )]),
            ..SnapshotMcpServer::default()
        });
        let refused = check_definition(&config, &local, false).err();
        assert!(
            refused.is_some_and(|r| r.detail.contains("secret `MOBILE_TOKEN`")),
            "a secret that is not listed was allowed"
        );
    }

    #[test]
    fn workspaces_must_lie_under_a_root_and_away_from_the_data_dir() {
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let work = dir.path().join("work");
        let inside = work.join("repo");
        let home = dir.path().join("home");
        let node_dir = home.join("node");
        for d in [&inside, &node_dir] {
            std::fs::create_dir_all(d).unwrap_or_else(|e| panic!("{e}"));
        }
        let config = config(&work);
        let trees = node_dir.join("worktrees");
        let dirspec = |p: &Path| WorkspaceSpec::Directory {
            path: p.to_string_lossy().into_owned(),
        };
        let resolved = resolve_workspace(&config, &node_dir, &trees, &dirspec(&inside), false)
            .unwrap_or_else(|e| panic!("{}", e.detail));
        // Programs get the plain form, never `\\?\` (cmd.exe refuses it).
        assert!(
            !resolved.to_string_lossy().starts_with(r"\\?\"),
            "{resolved:?}"
        );
        assert!(resolved.is_dir());
        let reason = |config: &NodeConfig, p: &Path| {
            resolve_workspace(config, &node_dir, &trees, &dirspec(p), false)
                .err()
                .map(|r| r.reason)
        };
        assert_eq!(reason(&config, &home), Some(RejectReason::PolicyDenied));
        assert_eq!(
            reason(&config, &work.join("missing")),
            Some(RejectReason::WorkspaceUnavailable)
        );
        assert_eq!(
            reason(&config, &inside.join("..").join("..")),
            Some(RejectReason::PolicyDenied)
        );
        // A root that contains the node's data directory still refuses it.
        let wide = self::config(dir.path());
        assert_eq!(reason(&wide, &node_dir), Some(RejectReason::PolicyDenied));
        assert_eq!(reason(&wide, &home), Some(RejectReason::PolicyDenied));
        assert!(reason(&wide, &inside).is_none());
    }

    #[cfg(windows)]
    #[test]
    fn working_directories_too_long_for_programs_are_refused() {
        let long = PathBuf::from(format!(r"\\?\C:\{}", "a".repeat(300)));
        assert_eq!(working_dir_for_programs(&long), None);
        assert_eq!(
            working_dir_for_programs(Path::new(r"\\?\C:\work\repo")),
            Some(PathBuf::from(r"C:\work\repo"))
        );
        assert_eq!(
            working_dir_for_programs(Path::new(r"\\?\Volume{0}\repo")),
            None
        );
    }

    #[tokio::test]
    async fn undeclared_and_held_resources_are_refused() {
        let mut config = NodeConfig::default();
        config.resources.insert(
            ResourceName::new("phone"),
            ResourceDef {
                description: None,
                probe: None,
                pre_use: None,
                probe_timeout_s: 1,
                desktop: None,
            },
        );
        let phone = ResourceName::new("phone");
        assert!(
            take_resources(&config, false, std::slice::from_ref(&phone), &[])
                .await
                .is_ok()
        );
        assert_eq!(
            take_resources(
                &config,
                false,
                std::slice::from_ref(&phone),
                std::slice::from_ref(&phone)
            )
            .await
            .err()
            .map(|r| r.reason),
            Some(RejectReason::ResourceBusy)
        );
        assert_eq!(
            take_resources(&config, false, &[ResourceName::new("screen")], &[])
                .await
                .err()
                .map(|r| r.reason),
            Some(RejectReason::ResourceMissing)
        );
    }

    /// Only the desktop depends on the screen: a resource named `screen`, or one that says so.
    #[tokio::test]
    async fn a_locked_screen_keeps_the_desktop_from_being_taken() {
        let config = NodeConfig::from_toml_str(
            "[resources.screen]\n[resources.phone]\n[resources.tv]\ndesktop = true\n",
        )
        .unwrap_or_else(|e| panic!("{e}"));
        for (name, taken) in [("screen", false), ("phone", true), ("tv", false)] {
            let wanted = [ResourceName::new(name)];
            let locked = take_resources(&config, true, &wanted, &[]).await;
            assert_eq!(locked.is_ok(), taken, "{name}");
            assert!(take_resources(&config, false, &wanted, &[]).await.is_ok());
        }
    }
}
