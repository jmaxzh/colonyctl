//! The commands that run or prepare programs on this machine: `up`, `node run` and
//! `init` (`docs/development.md` §3). Both programs run in the foreground, or in the
//! background as `up --install` and `node install` start them.

use std::path::{Path, PathBuf};

use anyhow::Context;
use colonyctl_hub::{Hub, HubHandle, HubOptions, LOCAL_NODE_NAME};
use colonyctl_node::{Node, NodeHandle, NodeOptions};
use colonyctl_platform::service::BackgroundProgram;
use colonyctl_platform::{create_private_dir, write_private_file};
use colonyctl_protocol::config::{HubConfig, NodeConfig};
use colonyctl_protocol::ids::NodeName;
use colonyctl_protocol::node::auth::NodeToken;
use colonyctl_runtimes::default_registry;
use serde_json::json;

use crate::cli::{InitArgs, UpArgs};
use crate::commands::install::upgrade;
use crate::failure::Failure;
use crate::home::Home;
use crate::output::Output;
use crate::program::{Reporter, answer_stop, stop_requested};

/// The commented starting `colonyctl.toml`.
pub const HUB_SAMPLE: &str = include_str!("../samples/colonyctl.toml");

/// The commented starting `node.toml`; `{workspace_roots}` is replaced.
const NODE_SAMPLE: &str = include_str!("../samples/node.toml");

/// Runs `serve` as `programs`, keeping their status files: `serve` calls
/// [`Reporter::ready`] once the program runs, and returns when it was asked to stop.
async fn reported(
    home: &Home,
    programs: &[BackgroundProgram],
    background: bool,
    serve: impl AsyncFnOnce(&mut Reporter) -> Result<(), Failure>,
) -> Result<u8, Failure> {
    let mut reporter = Reporter::starting(home, programs, background);
    let result = serve(&mut reporter).await;
    match &result {
        Ok(()) => reporter.stopped(),
        Err(failure) => {
            if background {
                tracing::error!("{failure}");
            }
            reporter.failed(&failure.error.message);
        }
    }
    result.map(|()| 0)
}

/// `colonyctl up`: the hub and its built-in node `local`, in the foreground until Ctrl+C;
/// `--after-restore` for the first start after a restore from a backup, `--background` as
/// `up --install` starts it.
pub async fn up(home: &Home, args: UpArgs, out: Output) -> Result<u8, Failure> {
    let programs = [BackgroundProgram::Hub, BackgroundProgram::Node];
    reported(home, &programs, args.background, async |reporter| {
        serve_hub(home, &args, out, reporter).await
    })
    .await
}

async fn serve_hub(
    home: &Home,
    args: &UpArgs,
    out: Output,
    reporter: &mut Reporter,
) -> Result<(), Failure> {
    let hub_config = home.read_hub_config()?;
    let node_config = home.read_node_config()?;
    if hub_config.is_none() || node_config.is_none() {
        tracing::warn!(
            "no configuration in {} yet; `colonyctl init` writes starting files",
            home.dir.display()
        );
    }
    let hub_config: HubConfig = hub_config.unwrap_or_default();
    let node_config: NodeConfig = node_config.unwrap_or_default();
    if node_config.policy.allowed_runtimes.is_empty() {
        tracing::warn!(
            "the local node allows no runtime, so it runs no jobs; see {} (`colonyctl init`)",
            home.node_config_path().display()
        );
    }

    let mut options = HubOptions::new(&home.dir, hub_config);
    options.after_restore = args.after_restore;
    let hub = Hub::start(options).await.context("cannot start the hub")?;
    let node = match start_local_node(home, &hub, node_config).await {
        Ok(node) => node,
        Err(e) => {
            if let Err(stop) = hub.shutdown().await {
                tracing::warn!("stopping the hub: {stop}");
            }
            return Err(e.into());
        }
    };
    is_ready(home, reporter)?;
    if args.background {
        // Not the login link: the log is a file.
        tracing::info!("the hub runs on {}", hub.api_url());
    } else {
        print_started(home, &hub, out);
    }

    wait_for_stop(
        home,
        args.background.then_some(BackgroundProgram::Hub),
        &node,
    )
    .await;
    if !out.json && !args.background {
        println!("Stopping...");
    }
    let node_result = node.shutdown().await;
    let hub_result = hub.shutdown().await;
    node_result.context("stopping the node")?;
    hub_result.context("stopping the hub")?;
    Ok(())
}

fn print_started(home: &Home, hub: &HubHandle, out: Output) {
    let login = hub.board_login_url();
    if out.json {
        out.print_json(&json!({
            "dataDir": home.dir,
            "apiUrl": hub.api_url(),
            "nodeUrl": hub.node_url(),
            "boardLoginUrl": login.as_ref().ok(),
        }));
    } else {
        println!(
            "colonyctl hub on {} (data directory {})",
            hub.api_url(),
            home.dir.display()
        );
        match &login {
            Ok(link) => println!(
                "Board: {link}\n  (one-time link, valid for 10 minutes; `colonyctl board` prints a new one)"
            ),
            Err(e) => eprintln!("colonyctl: no board link: {e}"),
        }
        println!("Press Ctrl+C to stop.");
    }
}

/// The program runs: its status says so, and if it is what an upgrade installed, it stays.
/// What the upgrade replaced goes at the next start.
fn is_ready(home: &Home, reporter: &mut Reporter) -> anyhow::Result<()> {
    if upgrade::undecided(home) {
        // Undecided, a later `install` would put the old database over this program's.
        upgrade::commit(home)?;
    } else {
        upgrade::clean(home);
    }
    reporter.ready();
    Ok(())
}

async fn start_local_node(
    home: &Home,
    hub: &HubHandle,
    config: NodeConfig,
) -> anyhow::Result<NodeHandle> {
    let token = hub
        .provision_node(&NodeName::new(LOCAL_NODE_NAME))
        .await
        .context("cannot provision the local node")?;
    let token_path = home.node_token_path(&config);
    write_private_file(&token_path, token.expose().as_bytes())
        .with_context(|| format!("cannot write {}", token_path.display()))?;
    let runtimes = default_registry(&config);
    let mut options = NodeOptions::new(home.node_dir(), hub.node_url(), token, config, runtimes);
    options.hubs_own = true;
    Node::start(options)
        .await
        .context("cannot start the local node")
}

/// `colonyctl node run`: this machine's node program, connecting to `[node] hub_url`
/// with the token from `[node] token_file`; `background` as `node install` starts it.
pub async fn node_run(home: &Home, background: bool, out: Output) -> Result<u8, Failure> {
    let programs = [BackgroundProgram::Node];
    reported(home, &programs, background, async |reporter| {
        serve_node(home, background, out, reporter).await
    })
    .await
}

async fn serve_node(
    home: &Home,
    background: bool,
    out: Output,
    reporter: &mut Reporter,
) -> Result<(), Failure> {
    let config = home.read_node_config()?.unwrap_or_default();
    let token_path = home.node_token_path(&config);
    let text = std::fs::read_to_string(&token_path).with_context(|| {
        format!(
            "cannot read the node token {} (written by `colonyctl up` or `colonyctl node install`)",
            token_path.display()
        )
    })?;
    let token: NodeToken = text
        .trim()
        .parse()
        .map_err(|e| anyhow::anyhow!("invalid node token in {}: {e}", token_path.display()))?;
    let hub_url = config.node.hub_url.clone();
    let runtimes = default_registry(&config);
    let node = Node::start(NodeOptions::new(
        home.node_dir(),
        &hub_url,
        token,
        config,
        runtimes,
    ))
    .await
    .context("cannot start the node")?;
    is_ready(home, reporter)?;
    if background {
        tracing::info!("the node connects to {hub_url}");
    } else if out.json {
        out.print_json(&json!({"dataDir": home.node_dir(), "hubUrl": hub_url}));
    } else {
        println!("colonyctl node connecting to {hub_url}. Press Ctrl+C to stop.");
    }
    wait_for_stop(home, background.then_some(BackgroundProgram::Node), &node).await;
    node.shutdown().await.context("stopping the node")?;
    Ok(())
}

/// Waits for a request to stop: a signal, or for a program in the background also its file.
/// One that must interrupt no job is declined while `node`, the node of this program, has one.
/// Jobs on other nodes go on without the hub.
async fn wait_for_stop(home: &Home, background: Option<BackgroundProgram>, node: &NodeHandle) {
    let requested = async {
        let Some(program) = background else {
            return std::future::pending().await;
        };
        loop {
            let request = stop_requested(home, program).await;
            if !request.only_if_idle {
                return;
            }
            let jobs = node.close_if_idle().err().unwrap_or(0);
            if let Err(e) = answer_stop(home, program, &request, jobs) {
                tracing::warn!("cannot answer the request to stop: {e:#}");
            }
            if jobs == 0 {
                return;
            }
            tracing::info!(jobs, "asked to stop if idle; jobs run, so it goes on");
        }
    };
    tokio::select! {
        () = wait_for_ctrl_c() => {}
        () = requested => {}
    }
}

/// Waits for a request to stop: Ctrl+C, also Ctrl+Break on Windows (the console event a
/// program can send to another process group, which is how scripts and tests stop
/// `up`), and SIGTERM on Unix (what service managers send).
async fn wait_for_ctrl_c() {
    #[cfg(windows)]
    let other = async {
        match tokio::signal::windows::ctrl_break() {
            Ok(mut signal) => {
                signal.recv().await;
            }
            Err(e) => {
                tracing::warn!("cannot listen for Ctrl+Break: {e}");
                std::future::pending::<()>().await;
            }
        }
    };
    #[cfg(unix)]
    let other = async {
        use tokio::signal::unix::{SignalKind, signal};
        match signal(SignalKind::terminate()) {
            Ok(mut signal) => {
                signal.recv().await;
            }
            Err(e) => {
                tracing::warn!("cannot listen for SIGTERM: {e}");
                std::future::pending::<()>().await;
            }
        }
    };
    #[cfg(not(any(windows, unix)))]
    let other = std::future::pending::<()>();
    tokio::select! {
        result = tokio::signal::ctrl_c() => {
            if let Err(e) = result {
                tracing::error!("cannot listen for Ctrl+C ({e}); stopping");
            }
        }
        () = other => {}
    }
}

/// The starting `node.toml` with `workspace_roots`.
pub fn node_sample(workspace_roots: &[PathBuf]) -> Result<String, Failure> {
    let roots: Vec<String> = workspace_roots
        .iter()
        .map(|root| {
            let text = root.to_str().ok_or_else(|| {
                Failure::invalid(
                    Some("workspace-root"),
                    format!("not UTF-8: {}", root.display()),
                )
            })?;
            // A JSON string is a valid TOML basic string.
            serde_json::to_string(text).map_err(|e| Failure::internal(e.to_string()))
        })
        .collect::<Result<_, _>>()?;
    Ok(NODE_SAMPLE.replace("{workspace_roots}", &roots.join(", ")))
}

/// `colonyctl init`: writes `colonyctl.toml` and `node/node.toml` unless they exist.
pub fn init(home: &Home, args: InitArgs, out: Output) -> Result<u8, Failure> {
    let roots = args
        .workspace_roots
        .iter()
        .map(|root| {
            std::path::absolute(root).map_err(|e| {
                Failure::invalid(
                    Some("workspace-root"),
                    format!("invalid directory {}: {e}", root.display()),
                )
            })
        })
        .collect::<Result<Vec<_>, _>>()?;
    for root in &roots {
        if !root.is_dir() {
            tracing::warn!("workspace root {} does not exist (yet)", root.display());
        }
    }
    create_private_dir(&home.dir)
        .with_context(|| format!("cannot create {}", home.dir.display()))?;
    create_private_dir(&home.node_dir())
        .with_context(|| format!("cannot create {}", home.node_dir().display()))?;
    let files = [
        (home.hub_config_path(), HUB_SAMPLE.to_owned()),
        (home.node_config_path(), node_sample(&roots)?),
    ];
    let mut written = Vec::new();
    let mut kept = Vec::new();
    for (path, content) in files {
        if path.exists() && !args.force {
            kept.push(path);
            continue;
        }
        write_file(&path, &content)?;
        written.push(path);
    }
    if out.json {
        out.print_json(&json!({"written": written, "kept": kept}));
    } else {
        for path in &written {
            println!("wrote {}", path.display());
        }
        for path in &kept {
            println!("kept {} (exists; --force overwrites it)", path.display());
        }
        if roots.is_empty() && !written.is_empty() {
            println!(
                "Jobs may run in no directory yet: add `workspace_roots` in {} \
                 (or run `colonyctl init --force --workspace-root <DIR>`).",
                home.node_config_path().display()
            );
        }
        println!("Then start the hub with `colonyctl up`.");
    }
    Ok(0)
}

fn write_file(path: &Path, content: &str) -> Result<(), Failure> {
    std::fs::write(path, content)
        .with_context(|| format!("cannot write {}", path.display()))
        .map_err(Failure::from)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_samples_are_valid_configuration() {
        let hub = HubConfig::from_toml_str(HUB_SAMPLE).unwrap_or_else(|e| panic!("{e}"));
        let expected = HubConfig {
            agents: hub.agents.clone(),
            ..HubConfig::default()
        };
        assert_eq!(hub, expected);
        assert_eq!(hub.agents.len(), 1);

        let empty = node_sample(&[]).unwrap_or_else(|e| panic!("{e}"));
        let node = NodeConfig::from_toml_str(&empty).unwrap_or_else(|e| panic!("{e}"));
        assert!(node.policy.workspace_roots.is_empty());
        assert_eq!(node.node, NodeConfig::default().node);
        // The MCP lists are written, empty: no URL server and no secret until listed.
        for key in ["\nmcp_urls = []\n", "\nmcp_secrets = []\n"] {
            assert!(empty.contains(key), "{key:?} missing");
        }
        assert!(node.policy.mcp_urls.is_empty() && node.policy.mcp_secrets.is_empty());
        assert!(node.policy.mcp_commands.is_empty());

        let root = std::env::temp_dir().join("a \"quoted\" dir");
        let text = node_sample(std::slice::from_ref(&root)).unwrap_or_else(|e| panic!("{e}"));
        let node = NodeConfig::from_toml_str(&text).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(node.policy.workspace_roots, vec![root]);
        assert_eq!(node.policy.allowed_runtimes.len(), 1);
    }

    #[test]
    fn init_keeps_existing_files() {
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let home = Home {
            dir: dir.path().join("h"),
            from_env: true,
        };
        let out = Output { json: true };
        let args = || InitArgs {
            workspace_roots: vec![dir.path().to_path_buf()],
            force: false,
        };
        assert_eq!(init(&home, args(), out).ok(), Some(0));
        assert!(home.hub_config().is_ok());
        let node = home.read_node_config().ok().flatten();
        assert!(node.is_some_and(|n| n.policy.workspace_roots.len() == 1));
        std::fs::write(home.hub_config_path(), "# mine\n").unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(init(&home, args(), out).ok(), Some(0));
        let kept = std::fs::read_to_string(home.hub_config_path()).unwrap_or_default();
        assert_eq!(kept, "# mine\n");
    }
}
