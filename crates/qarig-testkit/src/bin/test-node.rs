//! `test-node`: the node program in a process of its own, for end-to-end tests that
//! kill the node hard (`qarig_testkit::NodeProcess`).
//!
//! Usage: `test-node <node data dir> <hub url> <fake-codex> <CODEX_HOME> <workspace root>`.
//! It reads the node token from `node-token` in the data directory, starts the node with
//! `node.toml` from there, or `qarig_testkit::node_config` without one, and the Codex runtime running `fake-codex`, prints
//! `ready` on stdout, and shuts the node down cleanly when its stdin closes.
//!
//! `TEST_NODE_CLEANUP_MS` sets how often it removes what is no longer needed.
//!
//! `test-node hold <held> <go>` is a command for a resource's `pre_use` instead: it creates
//! the file `held` and ends once the file `go` exists.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use qarig_node::layout::{NODE_CONFIG_FILE_NAME, NODE_TOKEN_FILE_NAME};
use qarig_node::{Node, NodeOptions};
use qarig_protocol::config::NodeConfig;
use qarig_protocol::node::auth::NodeToken;
use qarig_testkit::{TestResult, fake_codex_registry, node_config};

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let [command, held, go] = args.as_slice()
        && command == "hold"
    {
        return hold(Path::new(held), Path::new(go));
    }
    let [node_dir, hub_url, fake_codex, codex_home, workspace] = args.as_slice() else {
        eprintln!(
            "usage: test-node <node data dir> <hub url> <fake-codex> <CODEX_HOME> <workspace root>"
        );
        return ExitCode::from(2);
    };
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(e) => {
            eprintln!("test-node: {e}");
            return ExitCode::FAILURE;
        }
    };
    let result = runtime.block_on(run(
        PathBuf::from(node_dir),
        hub_url,
        PathBuf::from(fake_codex),
        PathBuf::from(codex_home),
        PathBuf::from(workspace),
    ));
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("test-node: {e}");
            ExitCode::FAILURE
        }
    }
}

fn hold(held: &Path, go: &Path) -> ExitCode {
    if std::fs::write(held, "").is_err() {
        return ExitCode::FAILURE;
    }
    while !go.exists() {
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    ExitCode::SUCCESS
}

async fn run(
    node_dir: PathBuf,
    hub_url: &str,
    fake_codex: PathBuf,
    codex_home: PathBuf,
    workspace: PathBuf,
) -> TestResult {
    let text = std::fs::read_to_string(node_dir.join(NODE_TOKEN_FILE_NAME))?;
    let token: NodeToken = text.trim().parse()?;
    let config = match std::fs::read_to_string(node_dir.join(NODE_CONFIG_FILE_NAME)) {
        Ok(text) => NodeConfig::from_toml_str(&text)?,
        Err(_) => node_config(&workspace),
    };
    let mut options = NodeOptions::new(
        node_dir,
        hub_url,
        token,
        config,
        fake_codex_registry(&fake_codex, &codex_home),
    );
    // Not of the machine the test runs on.
    options.screen_lock = qarig_node::ScreenLock::new(|| Some(false));
    options.hubs_own = true;
    if let Ok(ms) = std::env::var("TEST_NODE_CLEANUP_MS") {
        options.cleanup_interval = std::time::Duration::from_millis(ms.parse()?);
    }
    let node = Node::start(options).await?;
    println!("ready");
    // Shut down cleanly when the test closes stdin.
    tokio::task::spawn_blocking(|| {
        let mut sink = Vec::new();
        let _ = std::io::stdin().read_to_end(&mut sink);
    })
    .await?;
    node.shutdown().await?;
    Ok(())
}
