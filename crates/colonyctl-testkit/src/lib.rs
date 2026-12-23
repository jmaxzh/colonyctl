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

use colonyctl_hub::layout::DB_FILE_NAME as HUB_DB_FILE_NAME;
use colonyctl_hub::{Hub, HubHandle, HubOptions, LOCAL_NODE_NAME};
use colonyctl_node::layout::{
    DB_FILE_NAME as NODE_DB_FILE_NAME, NODE_TOKEN_FILE_NAME, node_data_dir,
};
use colonyctl_node::{Node, NodeHandle, NodeOptions};
use colonyctl_platform::write_private_file;
use colonyctl_protocol::api::API_TOKEN_FILE_NAME;
use colonyctl_protocol::config::{HUB_CONFIG_FILE_NAME, HubConfig, NodeConfig};
use colonyctl_protocol::domain::{Permissions, RuntimeId};
use colonyctl_protocol::ids::NodeName;
use colonyctl_protocol::node::NODE_WS_PATH;
use colonyctl_protocol::node::auth::NodeToken;
use colonyctl_runtimes::{CodexOptions, CodexRuntime, RuntimeRegistry};
use tempfile::TempDir;

mod api;
mod process;
mod proxy;

pub use api::Api;
pub use process::{NodeProcess, process_alive};
pub use proxy::TcpProxy;

/// The path of the `test-node` binary (the node program in a process of its own), as a
/// `PathBuf`. Only usable in this crate's integration tests.
#[macro_export]
macro_rules! test_node {
    () => {
        ::std::path::PathBuf::from(env!("CARGO_BIN_EXE_test-node"))
    };
}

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

/// The agent [`hub_config`] defines: Codex, `workspace-write`, no verdict.
pub const TEST_AGENT: &str = "tester";

/// The agent [`hub_config`] defines that must report a structured verdict.
pub const JUDGE_AGENT: &str = "judge";

/// A hub configuration with two agents, [`TEST_AGENT`] and [`JUDGE_AGENT`] (Codex,
/// `workspace-write`; the judge reports a structured verdict). Everything else is the
/// default.
pub fn hub_config() -> TestResult<HubConfig> {
    let text = format!(
        "[agents.{TEST_AGENT}]\nruntime = \"codex\"\npermissions = \"workspace-write\"\n\n\
         [agents.{JUDGE_AGENT}]\nruntime = \"codex\"\npermissions = \"workspace-write\"\nverdict = \"structured\"\n"
    );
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

/// The options of a test node's Codex runtime: `fake_codex` with `codex_home` as
/// `CODEX_HOME`, in an interactive desktop session whatever session the tests run in (over
/// SSH on Windows they run in session 0, where the runtime would refuse sandboxed jobs).
/// Tests that act as a node in session 0 change it with
/// [`CodexOptions::with_interactive_session`].
pub fn fake_codex_options(fake_codex: &Path, codex_home: &Path) -> CodexOptions {
    CodexOptions::new()
        .with_executable(fake_codex)
        .with_codex_home(codex_home)
        .with_interactive_session(true)
}

/// The node registry of a test node: one Codex runtime with `options`.
pub fn codex_registry(options: CodexOptions) -> RuntimeRegistry {
    let mut runtimes = RuntimeRegistry::new();
    runtimes.register(Arc::new(CodexRuntime::new(options)));
    runtimes
}

/// The node registry of a test node: the Codex runtime with [`fake_codex_options`].
pub fn fake_codex_registry(fake_codex: &Path, codex_home: &Path) -> RuntimeRegistry {
    codex_registry(fake_codex_options(fake_codex, codex_home))
}

/// A hub and its local node, in a temporary directory that is removed when the cluster
/// is dropped. The hub runs in this process; the node runs in this process
/// ([`TestCluster::start`]) or in a process of its own ([`TestCluster::start_hub_only`]
/// and [`TestCluster::spawn_node`]).
///
/// The node dials the hub through a [`TcpProxy`], the way a remote node reaches the hub
/// through its SSH tunnel: the hub can be restarted on another port
/// ([`TestCluster::restart_hub`]) and the connection dropped
/// ([`TestCluster::drop_node_connection`]) while the node keeps running.
#[derive(Debug)]
pub struct TestCluster {
    hub: Option<HubHandle>,
    node: Option<NodeHandle>,
    config: HubConfig,
    proxy: TcpProxy,
    fake_codex: PathBuf,
    dir: TempDir,
}

impl TestCluster {
    /// Starts a hub with [`hub_config`] and an in-process node with [`node_config`]
    /// whose Codex runtime runs `fake_codex` (pass [`fake_codex!`]). Returns once both
    /// have started; the node may not be connected yet ([`TestCluster::node_online`]).
    pub async fn start(fake_codex: &Path) -> TestResult<Self> {
        Self::start_with(fake_codex, hub_config()?).await
    }

    /// Like [`TestCluster::start`], with another hub configuration.
    pub async fn start_with(fake_codex: &Path, config: HubConfig) -> TestResult<Self> {
        Self::start_prepared(fake_codex, config, |_| Ok(())).await
    }

    /// Like [`TestCluster::start_with`]; `prepare` gets the data directory before the
    /// hub starts, to create files the configuration names (skill directories,
    /// instructions).
    pub async fn start_prepared(
        fake_codex: &Path,
        config: HubConfig,
        prepare: impl FnOnce(&Path) -> TestResult,
    ) -> TestResult<Self> {
        Self::start_customized(fake_codex, config, prepare, |_, _| {}).await
    }

    /// Like [`TestCluster::start_with`]; `node` changes the in-process node's options
    /// before it starts, for example its policy or its runtimes (built with
    /// [`fake_codex_options`] and [`codex_registry`]). It gets the options and the
    /// cluster's `CODEX_HOME`.
    pub async fn start_with_node(
        fake_codex: &Path,
        config: HubConfig,
        node: impl FnOnce(&mut NodeOptions, &Path),
    ) -> TestResult<Self> {
        Self::start_customized(fake_codex, config, |_| Ok(()), node).await
    }

    async fn start_customized(
        fake_codex: &Path,
        config: HubConfig,
        prepare: impl FnOnce(&Path) -> TestResult,
        node: impl FnOnce(&mut NodeOptions, &Path),
    ) -> TestResult<Self> {
        let mut cluster = Self::start_hub_prepared(fake_codex, config, prepare).await?;
        let token = cluster.read_node_token()?;
        let mut options = NodeOptions::new(
            cluster.node_data_dir(),
            cluster.node_url(),
            token,
            node_config(&cluster.workspace()),
            fake_codex_registry(fake_codex, &cluster.codex_home()),
        );
        node(&mut options, &cluster.codex_home());
        cluster.node = Some(Node::start(options).await?);
        Ok(cluster)
    }

    /// Starts the hub only, provisions the node `local` and writes its token, like
    /// `colonyctl up` does; start the node with [`TestCluster::spawn_node`].
    pub async fn start_hub_only(fake_codex: &Path, config: HubConfig) -> TestResult<Self> {
        Self::start_hub_prepared(fake_codex, config, |_| Ok(())).await
    }

    async fn start_hub_prepared(
        fake_codex: &Path,
        config: HubConfig,
        prepare: impl FnOnce(&Path) -> TestResult,
    ) -> TestResult<Self> {
        let dir = tempfile::Builder::new().prefix("cc").tempdir()?;
        let root = dir.path();
        for sub in ["codex", "work"] {
            std::fs::create_dir_all(root.join(sub))?;
        }
        let home = root.join("home");
        // Private from the start, as `colonyctl init` creates it: the hub refuses to
        // restrict an existing directory holding files that are not colonyctl's.
        colonyctl_platform::create_private_dir(&home)?;
        prepare(&home)?;
        let hub = start_hub(&home, &config).await?;
        let proxy = match TcpProxy::start(hub.node_addr()).await {
            Ok(proxy) => proxy,
            Err(e) => {
                let _ = hub.shutdown().await;
                return Err(e);
            }
        };
        let cluster = Self {
            hub: Some(hub),
            node: None,
            config,
            proxy,
            fake_codex: fake_codex.to_path_buf(),
            dir,
        };
        let token = cluster
            .hub()?
            .provision_node(&NodeName::new(LOCAL_NODE_NAME))
            .await?;
        write_private_file(
            &cluster.node_data_dir().join(NODE_TOKEN_FILE_NAME),
            token.expose().as_bytes(),
        )?;
        Ok(cluster)
    }

    /// The running hub.
    pub fn hub(&self) -> TestResult<&HubHandle> {
        self.hub
            .as_ref()
            .ok_or_else(|| "the hub is not running".into())
    }

    /// The in-process node, if the cluster runs one.
    pub fn node(&self) -> Option<&NodeHandle> {
        self.node.as_ref()
    }

    /// The URL the node dials: the proxy in front of the hub's node port.
    pub fn node_url(&self) -> String {
        format!("ws://{}{NODE_WS_PATH}", self.proxy.addr())
    }

    /// An API client of the running hub.
    pub fn api(&self) -> TestResult<Api> {
        Ok(Api::new(self.hub()?.api_url(), self.api_token()?))
    }

    /// Stops the hub (cleanly when `graceful`, otherwise like a killed process: node
    /// connections end without `hub_shutting_down` and nothing about them is recorded,
    /// [`HubHandle::crash`]) and starts it again on the same data directory. The node
    /// keeps running and reconnects through the proxy.
    pub async fn restart_hub(&mut self, graceful: bool) -> TestResult {
        self.stop_hub(graceful).await?;
        self.start_hub_again().await
    }

    /// Stops the hub like [`TestCluster::restart_hub`] without starting it again; the
    /// node keeps running and keeps trying to reconnect.
    pub async fn stop_hub(&mut self, graceful: bool) -> TestResult {
        if let Some(hub) = self.hub.take() {
            if graceful {
                hub.shutdown().await?;
            } else {
                hub.crash();
            }
        }
        self.proxy.drop_connections();
        Ok(())
    }

    /// Starts the hub again on the same data directory after [`TestCluster::stop_hub`].
    pub async fn start_hub_again(&mut self) -> TestResult {
        let hub = start_hub(&self.data_dir(), &self.config).await?;
        self.proxy.set_target(hub.node_addr());
        self.hub = Some(hub);
        Ok(())
    }

    /// Closes the node's connection to the hub (both ends see it drop); the node
    /// reconnects.
    pub fn drop_node_connection(&self) {
        self.proxy.drop_connections();
    }

    /// Starts the node program in a process of its own (`test-node`, pass
    /// [`test_node!`]), with the same configuration an in-process node would get.
    pub fn spawn_node(&self, test_node: &Path) -> TestResult<NodeProcess> {
        NodeProcess::spawn(
            test_node,
            &self.node_data_dir(),
            &self.node_url(),
            &self.fake_codex,
            &self.codex_home(),
            &self.workspace(),
        )
    }

    /// Writes `colonyctl.toml` in the data directory with the hub's actual ports, so that
    /// the CLI and `colonyctl mcp` with `COLONYCTL_HOME` set to [`TestCluster::data_dir`]
    /// find the API. The running hub does not read the file.
    pub fn write_client_config(&self) -> TestResult {
        let hub = self.hub()?;
        let text = format!(
            "[hub]\napi_port = {}\nnode_port = {}\n",
            hub.api_addr().port(),
            hub.node_addr().port()
        );
        std::fs::write(self.data_dir().join(HUB_CONFIG_FILE_NAME), text)?;
        Ok(())
    }

    /// Waits until the hub shows the node `local` online.
    pub async fn node_online(&self) -> TestResult {
        let api = self.api()?;
        eventually(WAIT, || {
            let api = api.clone();
            async move {
                let nodes = api.get("/api/v1/nodes").await.ok()?;
                let online = nodes.as_array()?.iter().any(|n| {
                    n["name"] == LOCAL_NODE_NAME
                        && n["online"] == true
                        && n["acceptsNewWork"] == true
                });
                online.then_some(())
            }
        })
        .await
    }

    fn read_node_token(&self) -> TestResult<NodeToken> {
        let text = std::fs::read_to_string(self.node_data_dir().join(NODE_TOKEN_FILE_NAME))?;
        Ok(text.trim().parse()?)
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

    /// What `fake-codex` logged, one JSON value per line.
    pub fn fake_codex_log(&self) -> Vec<serde_json::Value> {
        std::fs::read_to_string(self.codex_home().join(FAKE_CODEX_LOG_FILE_NAME))
            .unwrap_or_default()
            .lines()
            .filter_map(|line| serde_json::from_str(line).ok())
            .collect()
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

    /// Opens the hub's database (read it while the hub runs: it uses WAL).
    pub fn hub_db(&self) -> TestResult<rusqlite::Connection> {
        open_read_only(&self.data_dir().join(HUB_DB_FILE_NAME))
    }

    /// Opens the node's database.
    pub fn node_db(&self) -> TestResult<rusqlite::Connection> {
        open_read_only(&self.node_data_dir().join(NODE_DB_FILE_NAME))
    }

    /// Stops the node (if it runs in this process), then the hub, then removes the
    /// directory.
    pub async fn shutdown(mut self) -> TestResult {
        let node: TestResult = match self.node.take() {
            Some(node) => node.shutdown().await.map_err(Into::into),
            None => Ok(()),
        };
        let hub: TestResult = match self.hub.take() {
            Some(hub) => hub.shutdown().await.map_err(Into::into),
            None => Ok(()),
        };
        node.and(hub)?;
        self.dir.close()?;
        Ok(())
    }
}

/// The binary `name` of this workspace in the directory of `next_to` (another binary of
/// the workspace, such as `env!("CARGO_BIN_EXE_colonyctl")`). Cargo only tells a crate's
/// integration tests where that crate's own binaries are; the `colonyctl` crate's tests
/// find `fake-codex` this way. It is built by `cargo test --workspace`, or by
/// `cargo build -p colonyctl-testkit --bins`.
pub fn workspace_binary(next_to: &Path, name: &str) -> TestResult<PathBuf> {
    let path = next_to.with_file_name(format!("{name}{}", std::env::consts::EXE_SUFFIX));
    if path.is_file() {
        Ok(path)
    } else {
        Err(format!(
            "{} is missing: run `cargo build -p colonyctl-testkit --bins` (or `cargo test --workspace`)",
            path.display()
        )
        .into())
    }
}

/// How long helpers wait for the system to reach a state.
pub const WAIT: Duration = Duration::from_secs(30);

async fn start_hub(home: &Path, config: &HubConfig) -> TestResult<HubHandle> {
    let any_port = SocketAddr::from((Ipv4Addr::LOCALHOST, 0));
    let mut options = HubOptions::new(home, config.clone());
    options.api_addr = any_port;
    options.node_addr = any_port;
    Ok(Hub::start(options).await?)
}

fn open_read_only(path: &Path) -> TestResult<rusqlite::Connection> {
    let conn = rusqlite::Connection::open_with_flags(
        path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    conn.busy_timeout(Duration::from_secs(5))?;
    Ok(conn)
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
