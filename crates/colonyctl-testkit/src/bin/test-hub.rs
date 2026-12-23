//! `test-hub`: the hub program in a process of its own, for end-to-end tests that kill the
//! hub hard (`colonyctl_testkit::HubProcess`).
//!
//! Usage: `test-hub <data dir> <config file> <api port> <node port> [<node token file>]`.
//! It starts the hub on the data directory with the configuration in `<config file>` (as
//! in `colonyctl.toml`), listening on `127.0.0.1` at the given ports (0: any free port).
//! With `<node token file>` it then provisions the node `local` and writes its token there,
//! like `colonyctl up`; without it every node keeps its token, so a node that kept running
//! reconnects after a restart. It prints `ready <api address> <node address>` on stdout and
//! shuts the hub down cleanly when its stdin closes.

use std::io::Read;
use std::net::{Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::process::ExitCode;

use colonyctl_hub::{Hub, HubOptions, LOCAL_NODE_NAME};
use colonyctl_platform::write_private_file;
use colonyctl_protocol::config::HubConfig;
use colonyctl_protocol::ids::NodeName;
use colonyctl_testkit::TestResult;

const USAGE: &str =
    "usage: test-hub <data dir> <config file> <api port> <node port> [<node token file>]";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let (data_dir, config_file, api_port, node_port, token_file) = match args.as_slice() {
        [data_dir, config_file, api_port, node_port, rest @ ..] if rest.len() <= 1 => {
            let (Ok(api_port), Ok(node_port)) = (api_port.parse(), node_port.parse()) else {
                eprintln!("{USAGE}");
                return ExitCode::from(2);
            };
            (
                PathBuf::from(data_dir),
                PathBuf::from(config_file),
                api_port,
                node_port,
                rest.first().map(PathBuf::from),
            )
        }
        _ => {
            eprintln!("{USAGE}");
            return ExitCode::from(2);
        }
    };
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(e) => {
            eprintln!("test-hub: {e}");
            return ExitCode::FAILURE;
        }
    };
    let result = runtime.block_on(run(data_dir, config_file, api_port, node_port, token_file));
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("test-hub: {e}");
            ExitCode::FAILURE
        }
    }
}

async fn run(
    data_dir: PathBuf,
    config_file: PathBuf,
    api_port: u16,
    node_port: u16,
    token_file: Option<PathBuf>,
) -> TestResult {
    let config = HubConfig::from_toml_str(&std::fs::read_to_string(&config_file)?)?;
    let mut options = HubOptions::new(data_dir, config);
    options.api_addr = SocketAddr::from((Ipv4Addr::LOCALHOST, api_port));
    options.node_addr = SocketAddr::from((Ipv4Addr::LOCALHOST, node_port));
    let hub = Hub::start(options).await?;
    if let Some(path) = token_file {
        let token = hub.provision_node(&NodeName::new(LOCAL_NODE_NAME)).await?;
        write_private_file(&path, token.expose().as_bytes())?;
    }
    println!("ready {} {}", hub.api_addr(), hub.node_addr());
    // Shut down cleanly when the test closes stdin; a test that kills the process hard
    // never gets here.
    tokio::task::spawn_blocking(|| {
        let mut sink = Vec::new();
        let _ = std::io::stdin().read_to_end(&mut sink);
    })
    .await?;
    hub.shutdown().await?;
    Ok(())
}
