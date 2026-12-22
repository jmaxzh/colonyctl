//! Test support for colonyctl: start a hub and a node in-process, wired the way
//! `colonyctl up` wires them, with the Codex runtime pointed at the `fake-codex` test
//! double. Used by the end-to-end tests in this crate's `tests/` directory.
//!
//! This crate is test-only (`publish = false`): it may depend on every crate of the
//! workspace and nothing may depend on it (architecture §13). Tests bind to
//! `127.0.0.1:0`, need no network, no Codex installation and no login, and never run a
//! real agent CLI.
//!
//! # A test cluster
//!
//! [`TestCluster::start`] creates a temporary directory (short names: Windows paths are
//! limited to 260 characters without long-path support):
//!
//! | Path | Role |
//! |---|---|
//! | `home/` | colonyctl's data directory, used by the hub (`colonyctl_hub::layout`) |
//! | `home/node/` | the node's data directory (`colonyctl_node::layout`), with `node-token` written from [`colonyctl_hub::HubHandle::provision_node`] like `colonyctl up` does |
//! | `codex/` | `CODEX_HOME` of the Codex runtime and of `fake-codex` |
//! | `work/` | the node's only workspace root |
//!
//! # fake-codex
//!
//! `fake-codex` (`src/bin/fake-codex.rs`) stands in for the `codex` executable. It answers
//! `--version` and speaks the `app-server` JSON-RPC protocol on stdio as far as the Codex
//! runtime uses it. It reads what to do from [`FAKE_CODEX_SCENARIO_FILE_NAME`] in its
//! `CODEX_HOME` ([`write_fake_codex_scenario`]), so tests running in parallel in one
//! process never share a scenario through environment variables, and logs what it
//! receives to [`FAKE_CODEX_LOG_FILE_NAME`] there. The scenarios are listed in
//! `docs/development.md` §5.1. Its path is only known to this crate's integration tests:
//! use [`fake_codex!`].

#![warn(missing_docs)]
#![forbid(unsafe_code)]

use std::error::Error;
use std::future::Future;
use std::net::{Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use colonyctl_hub::{Hub, HubHandle, HubOptions, LOCAL_NODE_NAME};
use colonyctl_node::layout::{NODE_TOKEN_FILE_NAME, node_data_dir};
use colonyctl_node::{Node, NodeHandle, NodeOptions};
use colonyctl_platform::write_private_file;
use colonyctl_protocol::api::API_TOKEN_FILE_NAME;
use colonyctl_protocol::config::{HubConfig, NodeConfig};
use colonyctl_protocol::domain::{Permissions, RuntimeId};
use colonyctl_protocol::ids::NodeName;
use colonyctl_runtimes::{CodexOptions, CodexRuntime, RuntimeRegistry};
use tempfile::TempDir;

/// The result type of test helpers and tests.
pub type TestResult<T = ()> = Result<T, Box<dyn Error + Send + Sync>>;

/// The path of the `fake-codex` binary, as a `PathBuf`. Only usable in this crate's
/// integration tests (`tests/`), where Cargo sets `CARGO_BIN_EXE_fake-codex`.
#[macro_export]
macro_rules! fake_codex {
    () => {
        ::std::path::PathBuf::from(env!("CARGO_BIN_EXE_fake-codex"))
    };
}

/// The version `fake-codex --version` reports (`codex-cli <version>`).
pub const FAKE_CODEX_VERSION: &str = "0.179.0";

/// The file in `CODEX_HOME` from which `fake-codex` reads its scenario.
pub const FAKE_CODEX_SCENARIO_FILE_NAME: &str = "fake-codex.json";

/// The file in `CODEX_HOME` where `fake-codex` logs its command line, colonyctl's
/// environment variables and every message it receives (one JSON object per line).
pub const FAKE_CODEX_LOG_FILE_NAME: &str = "fake-codex.log";

/// Makes `fake-codex` run `scenario` (for example `success` or `until-interrupted`, see
/// `docs/development.md` §5.1) when it is started with `codex_home` as `CODEX_HOME`.
pub fn write_fake_codex_scenario(codex_home: &Path, scenario: &str) -> TestResult {
    std::fs::create_dir_all(codex_home)?;
    let text = serde_json::json!({ "scenario": scenario }).to_string();
    std::fs::write(codex_home.join(FAKE_CODEX_SCENARIO_FILE_NAME), text)?;
    Ok(())
}

/// The agent [`hub_config`] defines.
pub const TEST_AGENT: &str = "tester";

/// A hub configuration with one agent, [`TEST_AGENT`]: Codex, `workspace-write`.
pub fn hub_config() -> TestResult<HubConfig> {
    let text =
        format!("[agents.{TEST_AGENT}]\nruntime = \"codex\"\npermissions = \"workspace-write\"\n");
    Ok(HubConfig::from_toml_str(&text)?)
}

/// A node configuration that allows Codex with `workspace-write` in directories under
/// `workspace_root`.
pub fn node_config(workspace_root: &Path) -> NodeConfig {
    let mut config = NodeConfig::default();
    config.policy.allowed_runtimes = vec![RuntimeId::Codex];
    config.policy.max_permissions = Permissions::WorkspaceWrite;
    config.policy.workspace_roots = vec![workspace_root.to_path_buf()];
    config
}

/// A hub and its local node running in this process, in a temporary directory that is
/// removed when the cluster is dropped.
#[derive(Debug)]
pub struct TestCluster {
    /// The hub.
    pub hub: HubHandle,
    /// The node, named [`LOCAL_NODE_NAME`].
    pub node: NodeHandle,
    dir: TempDir,
}

impl TestCluster {
    /// Starts a hub with [`hub_config`] and a node with [`node_config`] whose Codex
    /// runtime runs `fake_codex` (pass [`fake_codex!`]). Returns once both have started;
    /// the node may not be connected yet (see [`eventually`]).
    pub async fn start(fake_codex: &Path) -> TestResult<Self> {
        Self::start_with(fake_codex, hub_config()?).await
    }

    /// Like [`TestCluster::start`], with another hub configuration.
    pub async fn start_with(fake_codex: &Path, config: HubConfig) -> TestResult<Self> {
        let dir = tempfile::Builder::new().prefix("cc").tempdir()?;
        let root = dir.path();
        for sub in ["codex", "work"] {
            std::fs::create_dir_all(root.join(sub))?;
        }
        let home = root.join("home");

        let any_port = SocketAddr::from((Ipv4Addr::LOCALHOST, 0));
        let mut hub_options = HubOptions::new(&home, config);
        hub_options.api_addr = any_port;
        hub_options.node_addr = any_port;
        let hub = Hub::start(hub_options).await?;

        match Self::start_node(&hub, root, fake_codex).await {
            Ok(node) => Ok(Self { hub, node, dir }),
            Err(e) => {
                let _ = hub.shutdown().await;
                Err(e)
            }
        }
    }

    async fn start_node(hub: &HubHandle, root: &Path, fake_codex: &Path) -> TestResult<NodeHandle> {
        let token = hub.provision_node(&NodeName::new(LOCAL_NODE_NAME)).await?;
        let node_dir = node_data_dir(&root.join("home"));
        write_private_file(
            &node_dir.join(NODE_TOKEN_FILE_NAME),
            token.expose().as_bytes(),
        )?;
        let mut runtimes = RuntimeRegistry::new();
        runtimes.register(Arc::new(CodexRuntime::new(
            CodexOptions::new()
                .with_executable(fake_codex)
                .with_codex_home(root.join("codex")),
        )));
        let options = NodeOptions::new(
            node_dir,
            hub.node_url(),
            token,
            node_config(&root.join("work")),
            runtimes,
        );
        Ok(Node::start(options).await?)
    }

    /// colonyctl's data directory, which is the hub's.
    pub fn data_dir(&self) -> PathBuf {
        self.dir.path().join("home")
    }

    /// The node's data directory.
    pub fn node_data_dir(&self) -> PathBuf {
        node_data_dir(&self.data_dir())
    }

    /// `CODEX_HOME` of the Codex runtime and `fake-codex`.
    pub fn codex_home(&self) -> PathBuf {
        self.dir.path().join("codex")
    }

    /// Where `fake-codex` reads its scenario.
    pub fn fake_codex_scenario(&self) -> PathBuf {
        self.codex_home().join(FAKE_CODEX_SCENARIO_FILE_NAME)
    }

    /// The node's workspace root; dispatch directory workspaces below it.
    pub fn workspace(&self) -> PathBuf {
        self.dir.path().join("work")
    }

    /// The API token the hub wrote, for `Authorization: Bearer`.
    pub fn api_token(&self) -> TestResult<String> {
        let text = std::fs::read_to_string(self.data_dir().join(API_TOKEN_FILE_NAME))?;
        Ok(text.trim().to_owned())
    }

    /// Stops the node, then the hub, then removes the directory.
    pub async fn shutdown(self) -> TestResult {
        let node = self.node.shutdown().await;
        let hub = self.hub.shutdown().await;
        node?;
        hub?;
        self.dir.close()?;
        Ok(())
    }
}

/// Calls `check` every 50 ms until it returns `Some`, for at most `timeout`. Use it to
/// wait for something the system does in the background (a node coming online, a job
/// finishing) instead of sleeping for a fixed time.
pub async fn eventually<T, F, Fut>(timeout: Duration, mut check: F) -> TestResult<T>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Option<T>>,
{
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        if let Some(value) = check().await {
            return Ok(value);
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(format!("condition not met within {timeout:?}").into());
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}
