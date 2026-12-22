//! `test-node`: the node program in a process of its own, for end-to-end tests that
//! kill the node hard (`colonyctl_testkit::NodeProcess`).
//!
//! Usage: `test-node <node data dir> <hub url> <fake-codex> <CODEX_HOME> <workspace root>`.
//! It reads the node token from `node-token` in the data directory, starts the node with
//! `colonyctl_testkit::node_config` and the Codex runtime running `fake-codex`, prints
//! `ready` on stdout, and shuts the node down cleanly when its stdin closes.

use std::io::Read;
use std::path::PathBuf;
use std::process::ExitCode;

use colonyctl_node::layout::NODE_TOKEN_FILE_NAME;
use colonyctl_node::{Node, NodeOptions};
use colonyctl_protocol::node::auth::NodeToken;
use colonyctl_testkit::{TestResult, fake_codex_registry, node_config};

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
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

async fn run(
    node_dir: PathBuf,
    hub_url: &str,
    fake_codex: PathBuf,
    codex_home: PathBuf,
    workspace: PathBuf,
) -> TestResult {
    let text = std::fs::read_to_string(node_dir.join(NODE_TOKEN_FILE_NAME))?;
    let token: NodeToken = text.trim().parse()?;
    let options = NodeOptions::new(
        node_dir,
        hub_url,
        token,
        node_config(&workspace),
        fake_codex_registry(&fake_codex, &codex_home),
    );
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
