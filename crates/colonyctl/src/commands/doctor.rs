//! `colonyctl doctor`: checks the data directory, the hub and node programs (their locks and
//! status files), the configuration (and which agent MCP servers the local node's policy
//! refuses), the worktrees the node keeps although they are old, the session, Codex and
//! Claude Code (through the runtimes' own detection), the ports, the API, room for nodes'
//! files on the hub, the tunnels, the start at login and, on a node, sshd (architecture §11).
//!
//! What is checked depends on what the machine is for ([`Role`]): one that runs a node gets no
//! checks of the hub, and where that cannot be told, what only matters to a hub is a warning.

mod sshd;

use std::net::{Ipv4Addr, SocketAddr, TcpListener};
use std::path::{Path, PathBuf};

use colonyctl_hub::layout::{DB_FILE_NAME as HUB_DB_FILE_NAME, HUB_LOCK_FILE_NAME};
use colonyctl_hub::other_forwards;
use colonyctl_node::layout::{DB_FILE_NAME as NODE_DB_FILE_NAME, NODE_LOCK_FILE_NAME};
use colonyctl_platform::service::BackgroundProgram;
use colonyctl_platform::{PlatformError, interactive_session, is_private_file};
use colonyctl_protocol::api::{
    ErrorDetail, NodeView, StorageWarning, StorageWarningKind, TunnelState,
};
use colonyctl_protocol::config::{HubConfig, NodePolicy};
use colonyctl_protocol::domain::{RuntimeId, SnapshotMcpServer};
use colonyctl_runtimes::claude::SandboxSupport;
use colonyctl_runtimes::{
    BillingMode, ClaudeCodeRuntime, ClaudeOptions, CodexOptions, CodexRuntime, LoginState, Runtime,
};
use serde::Serialize;
use serde_json::json;

use crate::client::{ApiClient, decode};
use crate::commands::install::service_of;
use crate::failure::Failure;
use crate::home::Home;
use crate::output::{Output, wire};
use crate::program::{Held, ProgramStatus, State, lock_of, lock_state, read_status};

/// The result of one check.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    /// Fine.
    Ok,
    /// Worth a look; colonyctl still works.
    Warn,
    /// Something colonyctl needs is broken.
    Fail,
}

/// One check.
#[derive(Debug, Clone, Serialize)]
pub struct Check {
    /// What was checked.
    pub name: &'static str,
    /// The result.
    pub status: Status,
    /// What was found.
    pub detail: String,
}

fn check(name: &'static str, status: Status, detail: impl Into<String>) -> Check {
    Check {
        name,
        status,
        detail: detail.into(),
    }
}

/// Runs every check, finding Codex and Claude Code the way the node does; exits with 1
/// when one failed.
pub async fn doctor(home: &Home, out: Output) -> Result<u8, Failure> {
    let installed = installed_programs(home);
    let role = Role::of(home, installed.as_deref().unwrap_or_default());
    let mut checks = run_checks(home, role, CodexOptions::new(), ClaudeOptions::new()).await;
    checks.extend(login_check(home, installed));
    if role == Role::Node {
        checks.extend(sshd::checks(&sshd::config_file()));
    }
    let failed = checks.iter().any(|c| c.status == Status::Fail);
    if out.json {
        out.print_json(&json!({ "checks": checks }));
    } else {
        for c in &checks {
            let mark = match c.status {
                Status::Ok => "ok  ",
                Status::Warn => "warn",
                Status::Fail => "FAIL",
            };
            println!("{mark}  {:<15} {}", c.name, c.detail);
        }
    }
    Ok(u8::from(failed))
}

/// What this machine is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    /// It runs the hub, with a node of its own.
    Hub,
    /// It runs a node of a hub elsewhere, and no hub.
    Node,
    /// Neither is installed or runs, and the data directory does not tell.
    Unknown,
}

impl Role {
    /// The role, given the programs that are `installed`. Those and the running ones decide,
    /// before the files: a node may have been a hub once, and `init` writes `colonyctl.toml`
    /// everywhere.
    fn of(home: &Home, installed: &[BackgroundProgram]) -> Self {
        let runs = |program| {
            let (dir, file) = lock_of(home, program);
            lock_state(&dir, file) == Held::Yes
        };
        if installed.contains(&BackgroundProgram::Hub) || runs(BackgroundProgram::Hub) {
            return Self::Hub;
        }
        if installed.contains(&BackgroundProgram::Node) || runs(BackgroundProgram::Node) {
            return Self::Node;
        }
        let token =
            home.node_token_path(&home.read_node_config().ok().flatten().unwrap_or_default());
        let node = token.exists() || home.node_dir().join(NODE_DB_FILE_NAME).exists();
        if node && !home.dir.join(HUB_DB_FILE_NAME).exists() {
            Self::Node
        } else {
            Self::Unknown
        }
    }
}

/// The programs that start at login; [`PlatformError::NoService`] where colonyctl installs
/// nothing.
fn installed_programs(home: &Home) -> Result<Vec<BackgroundProgram>, PlatformError> {
    let mut installed = Vec::new();
    for program in [BackgroundProgram::Hub, BackgroundProgram::Node] {
        if service_of(home, program)?.1.registered()? {
            installed.push(program);
        }
    }
    Ok(installed)
}

/// What starts at login. Nothing where colonyctl installs nothing.
fn login_check(
    home: &Home,
    installed: Result<Vec<BackgroundProgram>, PlatformError>,
) -> Option<Check> {
    const NAME: &str = "start at login";
    let installed = match installed {
        Ok(installed) => installed,
        Err(PlatformError::NoService) => return None,
        Err(e) => return Some(check(NAME, Status::Warn, format!("cannot be checked: {e}"))),
    };
    Some(match installed.as_slice() {
        [] => check(
            NAME,
            Status::Ok,
            "nothing is installed (`colonyctl up --install`, `colonyctl node install`)",
        ),
        [program, ..] => {
            let (dir, file) = lock_of(home, *program);
            let name = program.name();
            if lock_state(&dir, file) == Held::No {
                check(
                    NAME,
                    Status::Warn,
                    format!("the {name} is installed, but not running"),
                )
            } else {
                check(NAME, Status::Ok, format!("the {name} is installed"))
            }
        }
    })
}

/// Whether a program runs, from its lock, and what its status file adds.
fn program_check(name: &'static str, held: Held, status: Option<&ProgramStatus>) -> Check {
    let program = name.trim_end_matches(" lock");
    let error = status
        .and_then(|s| s.last_error.as_ref())
        .map(|e| format!("; latest error ({}): {}", e.at, e.message))
        .unwrap_or_default();
    match (held, status) {
        (Held::Unknown, _) => check(name, Status::Warn, "cannot be checked"),
        (Held::Yes, Some(status)) if status.is_running() => check(
            name,
            if status.state == State::Ready {
                Status::Ok
            } else {
                Status::Warn
            },
            format!(
                "held: the {program} {} runs {} since {} (pid {}), {}{error}",
                status.version,
                if status.background {
                    "in the background"
                } else {
                    "in a terminal"
                },
                status.started_at,
                status.pid,
                wire(&status.state)
            ),
        ),
        (Held::Yes, _) => check(
            name,
            Status::Ok,
            format!("held: a {program} program is running on this directory"),
        ),
        (Held::No, Some(status)) => check(
            name,
            Status::Warn,
            format!(
                "free: no {program} program is running; the last one (pid {}) {}{error}",
                status.pid,
                if status.state == State::Failed {
                    "could not start"
                } else {
                    "ended without being stopped"
                }
            ),
        ),
        (Held::No, None) => check(
            name,
            Status::Ok,
            format!("free: no {program} program is running on this directory"),
        ),
    }
}

/// The checks. Codex and Claude Code are found the way the node finds them: the
/// executables `node.toml` sets in `[runtimes.codex] executable` and
/// `[runtimes.claude-code] executable`, otherwise with `codex` and `claude` (the default
/// options in `colonyctl doctor`).
pub async fn run_checks(
    home: &Home,
    role: Role,
    codex: CodexOptions,
    claude: ClaudeOptions,
) -> Vec<Check> {
    let mut codex = codex;
    let mut codex_source = "found automatically";
    let mut claude = claude;
    let mut claude_source = "found automatically";
    let mut claude_allowed = false;
    let mut checks = Vec::new();
    let node_only = role == Role::Node;

    // Data directory.
    let source = if home.from_env {
        "COLONYCTL_HOME"
    } else {
        "platform default"
    };
    if home.dir.is_dir() {
        match is_private_file(&home.dir) {
            Ok(true) => checks.push(check(
                "data directory",
                Status::Ok,
                format!("{} ({source}), user-only", home.dir.display()),
            )),
            Ok(false) => checks.push(check(
                "data directory",
                Status::Warn,
                format!(
                    "{} ({source}) is accessible to other users; it holds the API token",
                    home.dir.display()
                ),
            )),
            Err(e) => checks.push(check(
                "data directory",
                Status::Warn,
                format!(
                    "{} ({source}): cannot check access: {e}",
                    home.dir.display()
                ),
            )),
        }
    } else {
        checks.push(check(
            "data directory",
            Status::Warn,
            format!(
                "{} ({source}) does not exist yet; `colonyctl init` or `colonyctl up` creates it",
                home.dir.display()
            ),
        ));
    }

    // Locks.
    let hub_running = lock_state(&home.dir, HUB_LOCK_FILE_NAME);
    if !node_only {
        let status = read_status(home, BackgroundProgram::Hub);
        checks.push(program_check("hub lock", hub_running, status.as_ref()));
    }
    let node_running = lock_state(&home.node_dir(), NODE_LOCK_FILE_NAME);
    let node_status = read_status(home, BackgroundProgram::Node);
    checks.push(program_check(
        "node lock",
        node_running,
        node_status.as_ref(),
    ));

    // Configuration.
    let hub_config = match home.read_hub_config() {
        _ if node_only => HubConfig::default(),
        Ok(Some(config)) => {
            let names: Vec<&str> = config.agents.keys().map(|a| a.as_str()).collect();
            checks.push(check(
                "colonyctl.toml",
                if names.is_empty() {
                    Status::Warn
                } else {
                    Status::Ok
                },
                format!(
                    "agents: {}",
                    if names.is_empty() {
                        "none".to_owned()
                    } else {
                        names.join(", ")
                    }
                ),
            ));
            config
        }
        Ok(None) => {
            checks.push(check(
                "colonyctl.toml",
                Status::Warn,
                "missing: defaults, no agents (`colonyctl init` writes one)",
            ));
            HubConfig::default()
        }
        Err(e) => {
            checks.push(check("colonyctl.toml", Status::Fail, format!("{e:#}")));
            HubConfig::default()
        }
    };
    // The policy the local node runs with: the defaults when node.toml is missing.
    let mut repositories = 0;
    let policy = match home.read_node_config() {
        Ok(Some(config)) => {
            repositories = config.repos.len();
            if config.runtimes.codex.executable.is_some() {
                codex = colonyctl_runtimes::codex_options(&config);
                codex_source = "from node.toml";
            }
            if config.runtimes.claude_code.executable.is_some() {
                claude = colonyctl_runtimes::claude_options(&config);
                claude_source = "from node.toml";
            }
            claude_allowed = config.policy.allows_runtime(&RuntimeId::ClaudeCode);
            let runtimes: Vec<String> = config
                .policy
                .allowed_runtimes
                .iter()
                .map(ToString::to_string)
                .collect();
            let usable = !runtimes.is_empty() && !config.policy.workspace_roots.is_empty();
            checks.push(check(
                "node.toml",
                if usable { Status::Ok } else { Status::Warn },
                format!(
                    "runtimes: {}; workspace roots: {}; max permissions: {}",
                    if runtimes.is_empty() {
                        "none".to_owned()
                    } else {
                        runtimes.join(", ")
                    },
                    config.policy.workspace_roots.len(),
                    wire(&config.policy.max_permissions)
                ),
            ));
            Some(config.policy)
        }
        Ok(None) => {
            checks.push(check(
                "node.toml",
                Status::Warn,
                "missing: the local node allows no runtime (`colonyctl init` writes one)",
            ));
            Some(NodePolicy::default())
        }
        Err(e) => {
            checks.push(check("node.toml", Status::Fail, format!("{e:#}")));
            None
        }
    };
    if let Some(policy) = &policy {
        checks.extend(mcp_policy_checks(&hub_config, policy));
    }
    if repositories > 0 {
        checks.push(match colonyctl_node::check_git().await {
            Ok(version) => check(
                "git",
                Status::Ok,
                format!("{version}, for {repositories} registered repositories"),
            ),
            Err(problem) => check(
                "git",
                Status::Warn,
                format!("jobs cannot use the registered repositories: {problem}"),
            ),
        });
    }
    checks.extend(worktree_checks(&home.node_dir()));

    // The session of the node program, if it runs, since it starts the agents; otherwise of
    // this command, as the best guess where a program started from here would run.
    let node_session = node_status
        .filter(|status| node_running == Held::Yes && status.is_running())
        .and_then(|status| status.session_id);
    checks.push(
        match node_session.map(|id| id != 0).or(interactive_session()) {
            Some(true) if node_session.is_some() => check(
                "session",
                Status::Ok,
                "the node runs in the desktop session",
            ),
            Some(true) => check("session", Status::Ok, "interactive"),
            Some(false) if node_session.is_none() => check(
                "session",
                Status::Warn,
                "no node program runs, and this command runs outside the desktop session (over \
                 SSH?). An installed node starts in the desktop session; one started from here \
                 would not, and Codex's sandboxed commands time out there",
            ),
            Some(false) => check(
                "session",
                Status::Fail,
                "the node runs outside the desktop session (Windows session 0), where Codex's \
                 sandboxed commands time out; start it in the desktop session",
            ),
            None => check("session", Status::Warn, "cannot be checked"),
        },
    );

    // Codex, found the way the node finds it.
    let configured = codex.executable.clone();
    let info = CodexRuntime::new(codex).detect().await;
    if info.installed {
        let login = match info.login {
            LoginState::LoggedIn => "logged in",
            LoginState::LoggedOut => "not logged in",
            _ => "login unknown",
        };
        checks.push(check(
            "codex",
            if matches!(info.login, LoginState::LoggedOut) {
                Status::Warn
            } else {
                Status::Ok
            },
            format!(
                "{} at {} ({login}; {codex_source})",
                info.version.as_deref().unwrap_or("unknown version"),
                info.executable
                    .as_deref()
                    .map(|p| p.display().to_string())
                    .unwrap_or_else(|| "?".to_owned())
            ),
        ));
    } else {
        let detail = match configured.as_deref() {
            Some(path) if codex_source == "from node.toml" => format!(
                "not found at {} (node.toml `[runtimes.codex] executable`)",
                path.display()
            ),
            _ => "not found".to_owned(),
        };
        checks.push(check("codex", Status::Warn, detail));
    }
    for warning in &info.warnings {
        checks.push(check("codex", Status::Warn, warning.clone()));
    }

    let workspaces = policy
        .as_ref()
        .map(|policy| policy.workspace_roots.clone())
        .unwrap_or_default();
    claude_checks(
        &mut checks,
        claude,
        claude_source,
        claude_allowed,
        &workspaces,
    )
    .await;
    if node_only {
        return checks;
    }

    // Ports.
    for (name, port) in [
        ("api port", hub_config.hub.api_port),
        ("node port", hub_config.hub.node_port),
    ] {
        let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
        checks.push(match TcpListener::bind(addr) {
            Ok(listener) => {
                drop(listener);
                check(name, Status::Ok, format!("{addr} is free"))
            }
            Err(_) if hub_running == Held::Yes => check(
                name,
                Status::Ok,
                format!("{addr} is in use (by the running hub)"),
            ),
            Err(e) if role == Role::Hub => check(
                name,
                Status::Fail,
                format!("{addr} cannot be used ({e}); another program holds it"),
            ),
            // On a node it is the hub's tunnel.
            Err(e) => check(
                name,
                Status::Warn,
                format!(
                    "{addr} cannot be used ({e}); another program holds it. That matters only if \
                     the hub is to run here"
                ),
            ),
        });
    }

    // API.
    let mut tunnels = None;
    let mut storage = Vec::new();
    checks.push(match home.api_client() {
        Err(failure) if hub_running != Held::Yes => {
            check("api", Status::Warn, failure.error.message)
        }
        Err(failure) => check("api", Status::Fail, failure.to_string()),
        Ok(client) => match client.health().await {
            // Something answers but is not this data directory's hub: never only a warning.
            Err(failure) if failure.error.detail == ErrorDetail::HubUnverified => {
                check("api", Status::Fail, failure.to_string())
            }
            Err(_) if hub_running != Held::Yes => check(
                "api",
                Status::Warn,
                format!("not reachable at {} (no hub running)", client.base_url()),
            ),
            Err(failure) => check("api", Status::Fail, failure.to_string()),
            Ok(()) => match client.get(&["api", "v1", "agents"], &[]).await {
                Ok(_) => {
                    tunnels = Some(tunnel_checks(&hub_config, &client).await);
                    storage = storage_checks(&client).await;
                    check(
                        "api",
                        Status::Ok,
                        format!(
                            "{} proves it is this data directory's hub and accepts the token",
                            client.base_url()
                        ),
                    )
                }
                Err(failure) => check(
                    "api",
                    Status::Fail,
                    format!("{} answers but: {failure}", client.base_url()),
                ),
            },
        },
    });
    checks.extend(storage);
    // The hub says itself which tunnels it refuses because of the user's `ssh` configuration.
    checks.extend(match tunnels {
        Some(tunnels) => tunnels,
        None => forward_checks(&hub_config, Path::new("ssh")).await,
    });
    checks
}

/// A warning for every tunnel the hub refuses, because the user's `ssh` configuration forwards
/// ports for its destination too. `ssh -G` connects to nothing.
async fn forward_checks(config: &HubConfig, ssh: &Path) -> Vec<Check> {
    let mut checks = Vec::new();
    for (name, entry) in &config.nodes {
        let Some(destination) = &entry.ssh else {
            continue;
        };
        let problem = match other_forwards(ssh, destination).await {
            Ok(forwards) if forwards.is_empty() => continue,
            Ok(forwards) => format!(
                "your ssh configuration forwards ports for `{destination}`, so the hub opens no \
                 tunnel to it: {}",
                forwards.join(", ")
            ),
            Err(e) => format!("`ssh -G {destination}` fails: {e}"),
        };
        checks.push(check("tunnel", Status::Warn, format!("{name}: {problem}")));
    }
    checks
}

/// The tunnels the running hub should keep: every `[nodes.<name>] ssh`.
async fn tunnel_checks(config: &HubConfig, client: &ApiClient) -> Vec<Check> {
    const NAME: &str = "tunnel";
    let wanted: Vec<_> = config
        .nodes
        .iter()
        .filter(|(_, entry)| entry.ssh.is_some())
        .map(|(name, _)| name)
        .collect();
    if wanted.is_empty() {
        return Vec::new();
    }
    let nodes: Result<Vec<NodeView>, _> = client
        .get(&["api", "v1", "nodes"], &[])
        .await
        .and_then(decode);
    let nodes = match nodes {
        Ok(nodes) => nodes,
        Err(failure) => return vec![check(NAME, Status::Warn, failure.to_string())],
    };
    wanted
        .into_iter()
        .map(|name| {
            let Some(node) = nodes.iter().find(|node| node.name == *name) else {
                return check(
                    NAME,
                    Status::Warn,
                    format!(
                        "colonyctl.toml sets `[nodes.{name}] ssh`, but no node `{name}` is \
                         registered (`colonyctl node add {name} --token-file <file>`)"
                    ),
                );
            };
            match &node.tunnel {
                Some(tunnel) if tunnel.state == TunnelState::Up => check(
                    NAME,
                    Status::Ok,
                    format!(
                        "{name}: up{}",
                        if node.online {
                            ""
                        } else {
                            ", but its node program is not connected"
                        }
                    ),
                ),
                Some(tunnel) => check(
                    NAME,
                    Status::Warn,
                    format!(
                        "{name}: {}{}",
                        wire(&tunnel.state),
                        tunnel
                            .last_error
                            .as_ref()
                            .map(|e| format!("; latest error: {e}"))
                            .unwrap_or_default()
                    ),
                ),
                None => check(
                    NAME,
                    Status::Warn,
                    format!("{name}: the hub keeps none; restart it after changing `ssh`"),
                ),
            }
        })
        .collect()
}

/// One warning for every worktree the node on this machine keeps although it is old enough
/// to be removed, with the reason.
fn worktree_checks(node_dir: &Path) -> Vec<Check> {
    match colonyctl_node::kept_worktrees(node_dir) {
        Ok(kept) => kept
            .iter()
            .map(|worktree| {
                check(
                    "worktree kept",
                    Status::Warn,
                    format!("{}: {}", worktree.path.display(), worktree.reason),
                )
            })
            .collect(),
        Err(e) => vec![check(
            "worktree kept",
            Status::Warn,
            format!("the node's database cannot be read: {e}"),
        )],
    }
}

/// One warning for every limit that keeps the running hub from storing nodes' files.
async fn storage_checks(client: &ApiClient) -> Vec<Check> {
    let board = match client.get(&["api", "v1", "board"], &[]).await {
        Ok(value) => value,
        Err(failure) => {
            return vec![check(
                "storage",
                Status::Warn,
                format!("cannot be checked: {failure}"),
            )];
        }
    };
    let warnings: Vec<StorageWarning> = board
        .get("storageWarnings")
        .cloned()
        .and_then(|value| serde_json::from_value(value).ok())
        .unwrap_or_default();
    warnings
        .iter()
        .map(|warning| check("storage", Status::Warn, storage_text(warning)))
        .collect()
}

fn storage_text(warning: &StorageWarning) -> String {
    let gib = |bytes: u64| format!("{:.1} GiB", bytes as f64 / f64::from(1u32 << 30));
    let what = match (warning.kind, &warning.node) {
        (StorageWarningKind::DiskLow, _) => format!(
            "the hub's disk has {} free and keeps {}",
            gib(warning.bytes),
            gib(warning.limit)
        ),
        (_, node) => format!(
            "the hub stores {} of node `{}` and takes at most {}",
            gib(warning.bytes),
            node.as_ref().map_or("?", |name| name.as_str()),
            gib(warning.limit)
        ),
    };
    format!(
        "{what}: it refuses files (raw output, transcripts, telemetry); jobs go on and the nodes \
         keep the files for two weeks. Free space, or lower `[hub] keep_files_days`"
    )
}

/// One warning for everything the local node's `policy` refuses about an agent's MCP
/// server, with the entry that would allow it; one `ok` when it refuses nothing; nothing
/// when no agent uses MCP servers.
fn mcp_policy_checks(config: &HubConfig, policy: &NodePolicy) -> Vec<Check> {
    let mut checks = Vec::new();
    let mut servers = 0usize;
    for (agent, def) in &config.agents {
        for name in &def.mcp {
            let Some(server) = config.mcp.get(name) else {
                continue;
            };
            servers += 1;
            for refusal in policy.mcp_refusals(&SnapshotMcpServer::from(server)) {
                checks.push(check(
                    "mcp policy",
                    Status::Warn,
                    format!(
                        "agent `{agent}`, MCP server `{name}`: {refusal} is not allowed by \
                         node.toml; add {} to `[policy] {}`",
                        refusal.entry(),
                        refusal.policy_key()
                    ),
                ));
            }
        }
    }
    if checks.is_empty() && servers > 0 {
        checks.push(check(
            "mcp policy",
            Status::Ok,
            format!("node.toml allows every agent's MCP servers ({servers})"),
        ));
    }
    checks
}

/// Claude Code, found the way the node finds it: the executable, its version and login
/// (`claude auth status`), an API key that switches billing, the Agent SDK type version
/// the runtime follows, the sandbox, and settings files (managed, user, and the project
/// and local settings of the local node's `workspaces`) that override or widen what jobs
/// get. When Claude Code is neither installed nor allowed in `node.toml`, one line says
/// so.
async fn claude_checks(
    checks: &mut Vec<Check>,
    options: ClaudeOptions,
    source: &str,
    allowed: bool,
    workspaces: &[PathBuf],
) {
    const NAME: &str = "claude-code";
    let configured = options.executable.clone();
    let runtime = ClaudeCodeRuntime::new(options);
    let info = runtime.detect().await;
    if !info.installed && !allowed {
        checks.push(check(
            NAME,
            Status::Ok,
            "not found; node.toml does not allow it (`allowed_runtimes`)",
        ));
        return;
    }
    if info.installed {
        let login = match info.login {
            LoginState::LoggedIn => "logged in",
            LoginState::LoggedOut => "not logged in (run `claude` and log in)",
            _ => "login unknown",
        };
        let billing = match info.billing {
            BillingMode::Subscription => ", subscription",
            BillingMode::Api => ", API billing",
            _ => "",
        };
        checks.push(check(
            NAME,
            if matches!(info.login, LoginState::LoggedOut) {
                Status::Warn
            } else {
                Status::Ok
            },
            format!(
                "{} at {} ({login}{billing}; {source})",
                info.version.as_deref().unwrap_or("unknown version"),
                info.executable
                    .as_deref()
                    .map(|p| p.display().to_string())
                    .unwrap_or_else(|| "?".to_owned())
            ),
        ));
    } else {
        let detail = match configured.as_deref() {
            Some(path) if source == "from node.toml" => format!(
                "not found at {} (node.toml `[runtimes.claude-code] executable`)",
                path.display()
            ),
            _ => "not found, but node.toml allows it".to_owned(),
        };
        checks.push(check(NAME, Status::Warn, detail));
    }
    for warning in &info.warnings {
        checks.push(check(NAME, Status::Warn, warning.clone()));
    }
    let diagnosis = runtime.diagnose_in(workspaces);
    checks.push(check(
        NAME,
        Status::Ok,
        format!(
            "follows the Agent SDK types {} (Claude Code {}), documentation checked {}; \
             tested with fixtures and a test double, never the real CLI",
            diagnosis.sdk_types_version, diagnosis.followed_cli_version, diagnosis.docs_checked
        ),
    ));
    checks.push(match diagnosis.sandbox {
        SandboxSupport::NotOnNativeWindows => check(
            NAME,
            Status::Warn,
            "native Windows has no Claude Code sandbox: `workspace-write` jobs can edit files \
             but get no shell tool (Bash, PowerShell)",
        ),
        _ => check(
            NAME,
            Status::Ok,
            "`workspace-write` jobs run Bash in Claude Code's sandbox (on Linux it needs \
             bubblewrap and socat; a job fails at start without them)",
        ),
    });
    for warning in diagnosis.settings_warnings {
        checks.push(check(NAME, Status::Warn, warning));
    }
    for setting in diagnosis.widening_settings {
        checks.push(check(
            NAME,
            Status::Warn,
            format!(
                "{setting}: it would let `workspace-write` jobs write outside their workspace, so \
                 such Claude Code jobs are refused while it is set"
            ),
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn storage_warnings_name_the_limit() {
        let gib = 1u64 << 30;
        let disk = storage_text(&StorageWarning {
            kind: StorageWarningKind::DiskLow,
            node: None,
            bytes: gib / 2,
            limit: gib,
        });
        assert!(disk.contains("0.5 GiB free and keeps 1.0 GiB"), "{disk}");
        let node = storage_text(&StorageWarning {
            kind: StorageWarningKind::NodeLimit,
            node: Some(colonyctl_protocol::ids::NodeName::new("win-laptop")),
            bytes: 64 * gib,
            limit: 64 * gib,
        });
        assert!(node.contains("64.0 GiB of node `win-laptop`"), "{node}");
    }

    /// The worktrees the node recorded a reason for, and no others.
    #[test]
    fn kept_worktrees_are_listed_with_their_reason() {
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        assert!(worktree_checks(dir.path()).is_empty());
        let conn = colonyctl_node::db::open(&dir.path().join(colonyctl_node::db::DB_FILE_NAME))
            .unwrap_or_else(|e| panic!("{e}"));
        conn.execute_batch(
            "INSERT INTO worktrees (path, repo, lease_epoch, git_commit, state, created_at_ms,
                                    ready_at_ms, kept_reason)
             VALUES ('/wt/app-1-1', 'app', 1, 'c0ffee', 'ready', 1, 1, 'it is locked'),
                    ('/wt/app-2-2', 'app', 2, 'c0ffee', 'ready', 1, 1, NULL);",
        )
        .unwrap_or_else(|e| panic!("{e}"));
        let checks = worktree_checks(dir.path());
        assert_eq!(checks.len(), 1);
        assert_eq!(checks[0].detail, "/wt/app-1-1: it is locked");
        assert_eq!(checks[0].status, Status::Warn);
    }

    #[tokio::test]
    async fn checks_without_a_hub() {
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let home = Home {
            dir: dir.path().join("h"),
            from_env: true,
        };
        std::fs::create_dir_all(&home.dir).unwrap_or_else(|e| panic!("{e}"));
        // Ports nothing listens on, so the result does not depend on this machine.
        let free = || {
            TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
                .and_then(|l| l.local_addr())
                .map(|a| a.port())
                .unwrap_or_else(|e| panic!("{e}"))
        };
        let (api_port, node_port) = (free(), free());
        std::fs::write(
            home.hub_config_path(),
            format!("[hub]\napi_port = {api_port}\nnode_port = {node_port}\n"),
        )
        .unwrap_or_else(|e| panic!("{e}"));
        // Executables that do not exist: no real Codex or Claude Code runs in tests.
        let codex = CodexOptions::new().with_executable(dir.path().join("no-codex"));
        let claude = || ClaudeOptions::new().with_executable(dir.path().join("no-claude"));
        let checks = run_checks(&home, Role::Hub, codex, claude()).await;
        let status = |name: &str| {
            checks
                .iter()
                .find(|c| c.name == name)
                .map(|c| c.status)
                .unwrap_or_else(|| panic!("no check {name}: {checks:?}"))
        };
        assert_eq!(status("hub lock"), Status::Ok);
        assert_eq!(status("node lock"), Status::Ok);
        assert_eq!(status("colonyctl.toml"), Status::Warn); // no agents
        assert_eq!(status("node.toml"), Status::Warn); // missing
        assert_eq!(status("api port"), Status::Ok);
        assert_eq!(status("node port"), Status::Ok);
        assert_eq!(status("codex"), Status::Warn);
        // Not installed and not allowed: one line, not a warning.
        assert_eq!(status("claude-code"), Status::Ok);
        assert_eq!(checks.iter().filter(|c| c.name == "claude-code").count(), 1);
        // No hub runs here: unreachable is expected, not a failure.
        assert_eq!(status("api"), Status::Warn);
        assert!(
            checks
                .iter()
                .all(|c| c.status != Status::Fail || c.name == "session")
        );

        // A port held by another program fails.
        let held = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap_or_else(|e| panic!("{e}"));
        let port = held
            .local_addr()
            .map(|a| a.port())
            .unwrap_or_else(|e| panic!("{e}"));
        std::fs::write(
            home.hub_config_path(),
            format!("[hub]\napi_port = {port}\nnode_port = {node_port}\n"),
        )
        .unwrap_or_else(|e| panic!("{e}"));
        let checks = run_checks(
            &home,
            Role::Hub,
            CodexOptions::new().with_executable(dir.path().join("x")),
            claude(),
        )
        .await;
        let api_port_status = checks
            .iter()
            .find(|c| c.name == "api port")
            .map(|c| c.status);
        assert_eq!(api_port_status, Some(Status::Fail));

        // The executable node.toml names is the one checked, as the node uses it.
        let configured = dir.path().join("configured-codex");
        if let Some(parent) = home.node_config_path().parent() {
            std::fs::create_dir_all(parent).unwrap_or_else(|e| panic!("{e}"));
        }
        let configured_claude = dir.path().join("configured-claude");
        std::fs::write(
            home.node_config_path(),
            format!(
                "[policy]\nallowed_runtimes = [\"codex\", \"claude-code\"]\n\n\
                 [runtimes.codex]\nexecutable = '{}'\n\n\
                 [runtimes.claude-code]\nexecutable = '{}'\n",
                configured.display(),
                configured_claude.display()
            ),
        )
        .unwrap_or_else(|e| panic!("{e}"));
        let checks = run_checks(
            &home,
            Role::Hub,
            CodexOptions::new().with_executable(dir.path().join("x")),
            claude(),
        )
        .await;
        let claude_lines: Vec<&Check> = checks.iter().filter(|c| c.name == "claude-code").collect();
        assert_eq!(claude_lines[0].status, Status::Warn);
        assert!(
            claude_lines[0].detail.contains("configured-claude")
                && claude_lines[0].detail.contains("node.toml"),
            "{claude_lines:?}"
        );
        // Allowed: the whole section, with the SDK type version followed.
        assert!(
            claude_lines.iter().any(|c| c
                .detail
                .contains(colonyctl_runtimes::claude::SDK_TYPES_VERSION)),
            "{claude_lines:?}"
        );
        let codex = checks
            .iter()
            .find(|c| c.name == "codex")
            .map(|c| c.detail.clone())
            .unwrap_or_default();
        assert!(codex.contains("configured-codex"), "{codex}");
        assert!(codex.contains("node.toml"), "{codex}");
        let api_port = checks
            .iter()
            .find(|c| c.name == "api port")
            .map(|c| c.status);
        assert_eq!(api_port, Some(Status::Fail));
    }

    /// Settings of a workspace root that would widen `workspace-write` Claude Code jobs
    /// are reported, with the file and the key.
    #[tokio::test]
    async fn settings_that_widen_claude_jobs_are_reported() {
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let home = Home {
            dir: dir.path().join("h"),
            from_env: true,
        };
        let work = dir.path().join("work");
        std::fs::create_dir_all(work.join(".claude")).unwrap_or_else(|e| panic!("{e}"));
        std::fs::create_dir_all(home.node_dir()).unwrap_or_else(|e| panic!("{e}"));
        std::fs::write(
            home.node_config_path(),
            format!(
                "[policy]\nallowed_runtimes = [\"claude-code\"]\nworkspace_roots = ['{}']\n",
                work.display()
            ),
        )
        .unwrap_or_else(|e| panic!("{e}"));
        let settings = work.join(".claude").join("settings.json");
        std::fs::write(
            &settings,
            r#"{"permissions":{"additionalDirectories":["../shared"]},"sandbox":{"excludedCommands":["docker"]}}"#,
        )
        .unwrap_or_else(|e| panic!("{e}"));
        // An executable that does not exist, and directories of the test's own.
        let claude = ClaudeOptions::new()
            .with_executable(dir.path().join("no-claude"))
            .with_config_dir(dir.path().join("claude"))
            .with_managed_settings_dir(dir.path().join("managed"));
        let checks = run_checks(
            &home,
            Role::Hub,
            CodexOptions::new().with_executable(dir.path().join("no-codex")),
            claude,
        )
        .await;
        let widening: Vec<&Check> = checks
            .iter()
            .filter(|c| c.name == "claude-code" && c.detail.contains("additionalDirectories"))
            .collect();
        assert_eq!(widening.len(), 1, "{checks:?}");
        assert_eq!(widening[0].status, Status::Warn);
        assert!(
            widening[0].detail.contains(&settings.display().to_string()),
            "{widening:?}"
        );
        // Sandbox settings count where Bash runs in Claude Code's sandbox.
        let sandbox = checks
            .iter()
            .filter(|c| c.name == "claude-code" && c.detail.contains("sandbox.excludedCommands"))
            .count();
        assert_eq!(sandbox, usize::from(!cfg!(windows)), "{checks:?}");
    }
}

#[cfg(test)]
mod mcp_tests {
    use super::*;

    const HUB: &str = r#"
[agents.tester]
runtime = "codex"
mcp = ["mobile", "issues"]

[mcp.mobile]
command = "npx"
args = ["-y", "some-mobile-mcp"]
env = { TOKEN = "${node:MOBILE_TOKEN}" }

[mcp.issues]
url = "https://issues.example.com/mcp"
headers = { Authorization = "Bearer ${node:ISSUES_TOKEN}" }
"#;

    /// Every MCP server the local node would refuse is named with the entry to add.
    #[tokio::test]
    async fn names_what_the_node_policy_refuses() {
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let home = Home {
            dir: dir.path().join("h"),
            from_env: true,
        };
        std::fs::create_dir_all(home.node_dir()).unwrap_or_else(|e| panic!("{e}"));
        std::fs::write(home.hub_config_path(), HUB).unwrap_or_else(|e| panic!("{e}"));
        std::fs::write(
            home.node_config_path(),
            "[policy]\nmcp_secrets = [\"MOBILE_TOKEN\"]\n",
        )
        .unwrap_or_else(|e| panic!("{e}"));
        // Executables that do not exist: no real Codex or Claude Code runs in tests.
        let codex = || CodexOptions::new().with_executable(dir.path().join("no-codex"));
        let claude = || ClaudeOptions::new().with_executable(dir.path().join("no-claude"));
        let checks = run_checks(&home, Role::Hub, codex(), claude()).await;
        let mcp: Vec<&Check> = checks.iter().filter(|c| c.name == "mcp policy").collect();
        assert_eq!(mcp.len(), 3, "{mcp:?}");
        assert!(mcp.iter().all(|c| c.status == Status::Warn));
        let details: Vec<&str> = mcp.iter().map(|c| c.detail.as_str()).collect();
        assert!(
            details.iter().any(|d| d.contains("MCP server `mobile`")
                && d.contains(
                    r#"add ["npx", "-y", "some-mobile-mcp"] to `[policy] mcp_commands`"#
                )),
            "{details:?}"
        );
        assert!(
            details.iter().any(|d| d.contains("MCP server `issues`")
                && d.contains(r#"add "https://issues.example.com/mcp" to `[policy] mcp_urls`"#)),
            "{details:?}"
        );
        assert!(
            details
                .iter()
                .any(|d| d.contains(r#"add "ISSUES_TOKEN" to `[policy] mcp_secrets`"#)),
            "{details:?}"
        );
        assert!(
            !details.iter().any(|d| d.contains("MOBILE_TOKEN")),
            "{details:?}"
        );

        std::fs::write(
            home.node_config_path(),
            "[policy]\nmcp_commands = [[\"npx\", \"-y\", \"some-mobile-mcp\"]]\n\
             mcp_urls = [\"https://issues.example.com/\"]\n\
             mcp_secrets = [\"MOBILE_TOKEN\", \"ISSUES_TOKEN\"]\n",
        )
        .unwrap_or_else(|e| panic!("{e}"));
        let checks = run_checks(&home, Role::Hub, codex(), claude()).await;
        let mcp: Vec<&Check> = checks.iter().filter(|c| c.name == "mcp policy").collect();
        assert_eq!(mcp.len(), 1, "{mcp:?}");
        assert_eq!(mcp[0].status, Status::Ok);
    }
}

#[cfg(test)]
mod node_tests {
    use std::time::Duration;

    use colonyctl_hub::{Hub, HubOptions};
    use colonyctl_platform::DataDirLock;
    use colonyctl_protocol::ids::NodeName;

    use super::*;
    use crate::program::Reporter;

    fn home(dir: &tempfile::TempDir) -> Home {
        let home = Home {
            dir: dir.path().join("h"),
            from_env: true,
        };
        std::fs::create_dir_all(home.node_dir()).unwrap_or_else(|e| panic!("{e}"));
        home
    }

    async fn checks(home: &Home, dir: &tempfile::TempDir) -> Vec<Check> {
        // Executables that do not exist: no real Codex or Claude Code runs in tests.
        let codex = CodexOptions::new().with_executable(dir.path().join("no-codex"));
        let claude = ClaudeOptions::new().with_executable(dir.path().join("no-claude"));
        run_checks(home, Role::of(home, &[]), codex, claude).await
    }

    fn find<'a>(checks: &'a [Check], name: &str) -> &'a Check {
        checks
            .iter()
            .find(|c| c.name == name)
            .unwrap_or_else(|| panic!("no check {name}: {checks:?}"))
    }

    /// A machine that only runs a node: nothing about a hub, and what the node says itself.
    #[tokio::test]
    async fn a_node_machine() {
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let home = home(&dir);
        // As `init` writes on every machine.
        std::fs::write(home.hub_config_path(), "").unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(Role::of(&home, &[]), Role::Unknown, "nothing ran here yet");
        std::fs::write(home.node_dir().join("node-token"), "x").unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(Role::of(&home, &[]), Role::Node);

        Reporter::starting(&home, &[BackgroundProgram::Node], true).failed("the disk is full");
        let found = checks(&home, &dir).await;
        for of_the_hub in ["hub lock", "colonyctl.toml", "api port", "node port", "api"] {
            assert!(!found.iter().any(|c| c.name == of_the_hub), "{found:?}");
        }
        let node = find(&found, "node lock");
        assert_eq!(node.status, Status::Warn);
        assert!(node.detail.contains("the disk is full"), "{node:?}");

        let mut reporter = Reporter::starting(&home, &[BackgroundProgram::Node], true);
        let lock = DataDirLock::acquire(&home.node_dir(), NODE_LOCK_FILE_NAME)
            .unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(
            find(&checks(&home, &dir).await, "node lock").status,
            Status::Warn,
            "starting"
        );
        reporter.ready();
        let found = checks(&home, &dir).await;
        let node = find(&found, "node lock");
        assert_eq!(node.status, Status::Ok);
        assert!(node.detail.contains("in the background"), "{node:?}");
        if cfg!(windows) {
            let session = find(&found, "session").detail.clone();
            let own = interactive_session() == Some(true);
            assert_eq!(session.contains("the node runs"), own, "{session}");
        }

        std::fs::write(home.dir.join(HUB_DB_FILE_NAME), "").unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(Role::of(&home, &[]), Role::Node, "it runs a node");
        drop(lock);
        assert_eq!(Role::of(&home, &[]), Role::Unknown, "a hub ran here too");
        let node = [BackgroundProgram::Node];
        assert_eq!(Role::of(&home, &node), Role::Node);
        let hub = [BackgroundProgram::Hub];
        assert_eq!(Role::of(&home, &hub), Role::Hub);
    }

    /// A node that was a hub once, whose hub's tunnel holds the port: no failure either way.
    #[tokio::test]
    async fn a_node_with_a_hubs_database_does_not_fail() {
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let home = home(&dir);
        let tunnel = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap_or_else(|e| panic!("{e}"));
        let port = tunnel.local_addr().map_or(0, |a| a.port());
        let api = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .and_then(|l| l.local_addr())
            .map_or(0, |a| a.port());
        std::fs::write(
            home.hub_config_path(),
            format!("[hub]\napi_port = {api}\nnode_port = {port}\n"),
        )
        .unwrap_or_else(|e| panic!("{e}"));
        std::fs::write(home.dir.join(HUB_DB_FILE_NAME), "").unwrap_or_else(|e| panic!("{e}"));
        for (role, expected) in [
            (Role::Unknown, Some(Status::Warn)),
            (Role::Node, None),
            (Role::Hub, Some(Status::Fail)),
        ] {
            let codex = CodexOptions::new().with_executable(dir.path().join("no-codex"));
            let claude = ClaudeOptions::new().with_executable(dir.path().join("no-claude"));
            let found = run_checks(&home, role, codex, claude).await;
            let port = found.iter().find(|c| c.name == "node port");
            assert_eq!(port.map(|c| c.status), expected, "{role:?}");
            let failures = found.iter().filter(|c| c.status == Status::Fail).count();
            assert_eq!(failures, usize::from(role == Role::Hub), "{found:?}");
        }
    }

    /// `[nodes.<name>] ssh` without a node, and a tunnel that is down.
    #[tokio::test(flavor = "multi_thread")]
    async fn tunnels_the_hub_should_keep() {
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let config = HubConfig::from_toml_str(
            "[nodes.mac-mini]\nssh = \"me@mac-mini\"\n[nodes.typo]\nssh = \"me@win-laptop\"\n\
             [nodes.no-tunnel]\npriority = 1\n",
        )
        .unwrap_or_else(|e| panic!("{e}"));
        let mut options = HubOptions::new(dir.path().join("h"), config.clone());
        options.api_addr.set_port(0);
        options.node_addr.set_port(0);
        // No ssh runs.
        options.ssh = dir.path().join("no-ssh");
        let hub = Hub::start(options).await.unwrap_or_else(|e| panic!("{e}"));
        hub.provision_node(&NodeName::new("mac-mini"))
            .await
            .unwrap_or_else(|e| panic!("{e}"));
        let token = std::fs::read_to_string(dir.path().join("h").join("api-token"))
            .unwrap_or_else(|e| panic!("{e}"));
        let base = url::Url::parse(&hub.api_url()).unwrap_or_else(|e| panic!("{e}"));
        let client =
            ApiClient::new(base, token.trim().to_owned()).unwrap_or_else(|e| panic!("{e}"));
        let mut found = Vec::new();
        for _ in 0..100 {
            found = tunnel_checks(&config, &client).await;
            if found.iter().any(|c| c.detail.contains("no-ssh")) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert_eq!(found.len(), 2, "{found:?}");
        assert!(found.iter().all(|c| c.status == Status::Warn), "{found:?}");
        assert!(found[0].detail.starts_with("mac-mini: "), "{found:?}");
        assert!(found[0].detail.contains("no-ssh"), "{found:?}");
        assert!(found[1].detail.contains("no node `typo`"), "{found:?}");
        // Without the hub too, `doctor` says what `ssh` would do.
        let asked = forward_checks(&config, &dir.path().join("no-ssh")).await;
        assert_eq!(asked.len(), 2, "{asked:?}");
        assert!(asked[0].detail.contains("ssh -G me@mac-mini"), "{asked:?}");
        let _ = hub.shutdown().await;
    }
}
