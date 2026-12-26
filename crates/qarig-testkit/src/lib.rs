//! Test support for qarig: start a hub and a node in-process (or each in a process of
//! its own, to kill it hard), wired the way `qarig up` wires them, with the Codex
//! runtime pointed at the `fake-codex` test double. Used by the end-to-end tests in this
//! crate's `tests/` directory.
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
//! | `home/` | qarig's data directory, used by the hub (`qarig_hub::layout`) |
//! | `home/node/` | the node's data directory (`qarig_node::layout`), with `node-token` written from [`qarig_hub::HubHandle::provision_node`] like `qarig up` does |
//! | `codex/` | `CODEX_HOME` of the Codex runtime and of `fake-codex` |
//! | `claude/` | `CLAUDE_CONFIG_DIR` of the Claude Code runtime and of `fake-claude`, when the cluster offers it ([`TestCluster::start_with_claude`]) |
//! | `work/` | the node's only workspace root |
//! | `hub.toml` | the hub configuration, written for `test-hub` when the hub runs in a process of its own ([`TestCluster::start_with_hub_process`]) |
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
//!
//! # fake-claude
//!
//! `fake-claude` (`src/bin/fake-claude.rs`) stands in for the `claude` executable: it
//! accepts only the CLI reference's flags, reads stream-json on stdin and writes messages
//! shaped after the Agent SDK types, from the scenario in [`FAKE_CLAUDE_SCENARIO_FILE_NAME`]
//! in its `CLAUDE_CONFIG_DIR` ([`write_fake_claude_scenario`]), and logs to
//! [`FAKE_CLAUDE_LOG_FILE_NAME`] there (`docs/development.md` §5.2). Use [`fake_claude!`]
//! and [`fake_claude_options`]. No test runs the real `claude` CLI (ADR 0018).

#![warn(missing_docs)]
#![forbid(unsafe_code)]

use std::error::Error;
use std::future::Future;
use std::net::{Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use qarig_hub::layout::DB_FILE_NAME as HUB_DB_FILE_NAME;
use qarig_hub::{Hub, HubHandle, HubOptions, LOCAL_NODE_NAME};
use qarig_node::layout::{DB_FILE_NAME as NODE_DB_FILE_NAME, NODE_TOKEN_FILE_NAME, node_data_dir};
use qarig_node::{Node, NodeHandle, NodeOptions};
use qarig_platform::write_private_file;
use qarig_protocol::api::API_TOKEN_FILE_NAME;
use qarig_protocol::config::{HUB_CONFIG_FILE_NAME, HubConfig, NodeConfig};
use qarig_protocol::domain::{Permissions, RuntimeId};
use qarig_protocol::ids::NodeName;
use qarig_protocol::node::NODE_WS_PATH;
use qarig_protocol::node::auth::NodeToken;
use qarig_runtimes::{
    ClaudeCodeRuntime, ClaudeOptions, CodexOptions, CodexRuntime, RuntimeRegistry,
};
use tempfile::TempDir;

mod api;
mod process;
mod proxy;
pub mod script;

pub use api::Api;
pub use process::{HubProcess, NodeProcess, grandchild_process, logged_process, running_process};
pub use proxy::TcpProxy;

/// The path of the `test-node` binary (the node program in a process of its own), as a
/// `PathBuf`. Only usable in this crate's integration tests.
#[macro_export]
macro_rules! test_node {
    () => {
        ::std::path::PathBuf::from(env!("CARGO_BIN_EXE_test-node"))
    };
}

/// The path of the `test-hub` binary (the hub program in a process of its own), as a
/// `PathBuf`. Only usable in this crate's integration tests.
#[macro_export]
macro_rules! test_hub {
    () => {
        ::std::path::PathBuf::from(env!("CARGO_BIN_EXE_test-hub"))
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

/// The account id `fake-codex` puts on its telemetry records (`user.account_id`), like
/// Codex does; it must never leave the node.
pub const FAKE_CODEX_ACCOUNT_ID: &str = "fake-account-0001";

/// The e-mail address `fake-codex` reports for its account and puts on its telemetry
/// records (`user.email`); it must never leave the node.
pub const FAKE_CODEX_EMAIL: &str = "user@example.test";

/// The file in `CODEX_HOME` from which `fake-codex` reads its scenario.
pub const FAKE_CODEX_SCENARIO_FILE_NAME: &str = "fake-codex.json";

/// The file in `CODEX_HOME` where `fake-codex` logs its command line, qarig's
/// environment variables and every message it receives (one JSON object per line).
pub const FAKE_CODEX_LOG_FILE_NAME: &str = "fake-codex.log";

/// The path of the `fake-claude` binary, as a `PathBuf`. Only usable in this crate's
/// integration tests (`tests/`), where Cargo sets `CARGO_BIN_EXE_fake-claude`.
#[macro_export]
macro_rules! fake_claude {
    () => {
        ::std::path::PathBuf::from(env!("CARGO_BIN_EXE_fake-claude"))
    };
}

/// The version `fake-claude --version` reports (`<version> (Claude Code)`): the Claude Code
/// version whose documentation the runtime follows.
pub const FAKE_CLAUDE_VERSION: &str = qarig_runtimes::claude::FOLLOWED_CLI_VERSION;

/// The account UUID `fake-claude` sends in its telemetry (`user.account_uuid`;
/// fictional).
pub const FAKE_CLAUDE_ACCOUNT_UUID: &str = "0f0e0d0c-0b0a-4909-8807-060504030201";

/// The e-mail address `fake-claude` sends in its telemetry (`user.email`; fictional).
pub const FAKE_CLAUDE_EMAIL: &str = "user@example.test";

/// The file in `CLAUDE_CONFIG_DIR` from which `fake-claude` reads its scenario.
pub const FAKE_CLAUDE_SCENARIO_FILE_NAME: &str = "fake-claude.json";

/// The file in `CLAUDE_CONFIG_DIR` where `fake-claude` logs its command line, the names of
/// its environment variables and every line it receives (one JSON object per line).
pub const FAKE_CLAUDE_LOG_FILE_NAME: &str = "fake-claude.log";

/// Makes `fake-claude` run `scenario` (for example `success` or `until-interrupted`, see
/// `docs/development.md` §5.2) when it is started with `config_dir` as
/// `CLAUDE_CONFIG_DIR`.
pub fn write_fake_claude_scenario(config_dir: &Path, scenario: &str) -> TestResult {
    std::fs::create_dir_all(config_dir)?;
    let text = serde_json::json!({ "scenario": scenario }).to_string();
    std::fs::write(config_dir.join(FAKE_CLAUDE_SCENARIO_FILE_NAME), text)?;
    Ok(())
}

/// The directory in a test's `CLAUDE_CONFIG_DIR` that stands in for the machine's managed
/// settings directory ([`fake_claude_options`]); it exists only when a test creates it.
pub const FAKE_CLAUDE_MANAGED_DIR_NAME: &str = "managed";

/// The options of a test node's Claude Code runtime: `fake_claude` with `config_dir` as
/// `CLAUDE_CONFIG_DIR`, and `config_dir/managed` ([`FAKE_CLAUDE_MANAGED_DIR_NAME`]) as the
/// managed settings directory, so that the machine's managed settings never change a
/// test's result. Tests never let the runtime look for a `claude` of its own.
pub fn fake_claude_options(fake_claude: &Path, config_dir: &Path) -> ClaudeOptions {
    ClaudeOptions::new()
        .with_executable(fake_claude)
        .with_config_dir(config_dir)
        .with_managed_settings_dir(config_dir.join(FAKE_CLAUDE_MANAGED_DIR_NAME))
}

/// Makes `fake-codex` run `scenario` (for example `success` or `until-interrupted`, see
/// `docs/development.md` §5.1) when it is started with `codex_home` as `CODEX_HOME`.
pub fn write_fake_codex_scenario(codex_home: &Path, scenario: &str) -> TestResult {
    std::fs::create_dir_all(codex_home)?;
    let text = serde_json::json!({ "scenario": scenario }).to_string();
    std::fs::write(codex_home.join(FAKE_CODEX_SCENARIO_FILE_NAME), text)?;
    Ok(())
}

/// Makes `fake-codex` play a script: one list of actions per turn ([`script`]).
pub fn write_fake_codex_script(codex_home: &Path, turns: serde_json::Value) -> TestResult {
    std::fs::create_dir_all(codex_home)?;
    let text = serde_json::json!({ "scenario": script::SCRIPT_SCENARIO, "turns": turns });
    std::fs::write(
        codex_home.join(FAKE_CODEX_SCENARIO_FILE_NAME),
        text.to_string(),
    )?;
    Ok(())
}

/// Makes `fake-claude` play a script: one list of actions per turn ([`script`]).
pub fn write_fake_claude_script(config_dir: &Path, turns: serde_json::Value) -> TestResult {
    std::fs::create_dir_all(config_dir)?;
    let text = serde_json::json!({ "scenario": script::SCRIPT_SCENARIO, "turns": turns });
    std::fs::write(
        config_dir.join(FAKE_CLAUDE_SCENARIO_FILE_NAME),
        text.to_string(),
    )?;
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

/// The Claude Code agent [`claude_hub_config`] adds: `workspace-write`, with a structured
/// verdict.
pub const CLAUDE_AGENT: &str = "claude-tester";

/// [`hub_config`] with the Claude Code agent [`CLAUDE_AGENT`].
pub fn claude_hub_config() -> TestResult<HubConfig> {
    let mut config = hub_config()?;
    let text = format!(
        "[agents.{CLAUDE_AGENT}]\nruntime = \"claude-code\"\npermissions = \"workspace-write\"\nverdict = \"structured\"\n"
    );
    config
        .agents
        .extend(HubConfig::from_toml_str(&text)?.agents);
    Ok(config)
}

/// The directory of a cluster that is `CLAUDE_CONFIG_DIR` for its Claude Code runtime.
const CLAUDE_DIR_NAME: &str = "claude";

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
/// is dropped. The hub runs in this process, or in a process of its own
/// ([`TestCluster::start_with_hub_process`]) that can be killed hard; the node runs in
/// this process ([`TestCluster::start`]) or in a process of its own
/// ([`TestCluster::start_hub_only`] and [`TestCluster::spawn_node`]).
///
/// The node dials the hub through a [`TcpProxy`], the way a remote node reaches the hub
/// through its SSH tunnel: the hub can be restarted on another port
/// ([`TestCluster::restart_hub`]) and the connection dropped
/// ([`TestCluster::drop_node_connection`]) while the node keeps running.
#[derive(Debug)]
pub struct TestCluster {
    // Fields drop in order: a hub process is killed before its directory is removed.
    hub: Option<RunningHub>,
    /// `test-hub`, when the hub runs in a process of its own.
    test_hub: Option<PathBuf>,
    node: Option<NodeHandle>,
    config: HubConfig,
    proxy: TcpProxy,
    fake_codex: PathBuf,
    dir: TempDir,
}

/// The hub of a [`TestCluster`].
#[derive(Debug)]
enum RunningHub {
    InProcess(HubHandle),
    Process(HubProcess),
}

impl RunningHub {
    fn api_addr(&self) -> SocketAddr {
        match self {
            Self::InProcess(hub) => hub.api_addr(),
            Self::Process(hub) => hub.api_addr(),
        }
    }

    fn node_addr(&self) -> SocketAddr {
        match self {
            Self::InProcess(hub) => hub.node_addr(),
            Self::Process(hub) => hub.node_addr(),
        }
    }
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
        Self::start_customized(fake_codex, None, config, prepare, |_, _| {}).await
    }

    /// Like [`TestCluster::start_with`], with the hub in a process of its own
    /// (`test-hub`, pass [`test_hub!`]): [`TestCluster::stop_hub`] and
    /// [`TestCluster::restart_hub`] kill it hard (`TerminateProcess`, `SIGKILL`) unless
    /// they stop it cleanly. [`TestCluster::hub`] is not available; use
    /// [`TestCluster::api`] and [`TestCluster::hub_pid`].
    pub async fn start_with_hub_process(
        fake_codex: &Path,
        test_hub: &Path,
        config: HubConfig,
    ) -> TestResult<Self> {
        Self::start_customized(fake_codex, Some(test_hub), config, |_| Ok(()), |_, _| {}).await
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
        Self::start_customized(fake_codex, None, config, |_| Ok(()), node).await
    }

    async fn start_customized(
        fake_codex: &Path,
        test_hub: Option<&Path>,
        config: HubConfig,
        prepare: impl FnOnce(&Path) -> TestResult,
        node: impl FnOnce(&mut NodeOptions, &Path),
    ) -> TestResult<Self> {
        let mut cluster = Self::start_hub_prepared(fake_codex, test_hub, config, prepare).await?;
        let token = cluster.read_node_token()?;
        let mut options = NodeOptions::new(
            cluster.node_data_dir(),
            cluster.node_url(),
            token,
            node_config(&cluster.workspace()),
            fake_codex_registry(fake_codex, &cluster.codex_home()),
        );
        // Not of the machine the test runs on.
        options.screen_lock = qarig_node::ScreenLock::new(|| Some(false));
        options.hubs_own = true;
        node(&mut options, &cluster.codex_home());
        cluster.node = Some(Node::start(options).await?);
        Ok(cluster)
    }

    /// Like [`TestCluster::start`], with [`claude_hub_config`] and a node that also offers
    /// Claude Code: its runtime runs `fake_claude` (pass [`fake_claude!`]) with the
    /// cluster's `claude/` directory as `CLAUDE_CONFIG_DIR` ([`TestCluster::claude_config_dir`];
    /// write the scenario there with [`write_fake_claude_scenario`]).
    pub async fn start_with_claude(fake_codex: &Path, fake_claude: &Path) -> TestResult<Self> {
        Self::start_with_claude_prepared(fake_codex, fake_claude, claude_hub_config()?, |_| Ok(()))
            .await
    }

    /// Like [`TestCluster::start_with_claude`], with another hub configuration; `prepare`
    /// gets the data directory before the hub starts, to create files the configuration
    /// names (skill directories, instructions).
    pub async fn start_with_claude_prepared(
        fake_codex: &Path,
        fake_claude: &Path,
        config: HubConfig,
        prepare: impl FnOnce(&Path) -> TestResult,
    ) -> TestResult<Self> {
        let fake_claude = fake_claude.to_path_buf();
        Self::start_customized(
            fake_codex,
            None,
            config,
            prepare,
            move |options, codex_home| {
                let config_dir = codex_home.with_file_name(CLAUDE_DIR_NAME);
                options
                    .config
                    .policy
                    .allowed_runtimes
                    .push(RuntimeId::ClaudeCode);
                options
                    .runtimes
                    .register(Arc::new(ClaudeCodeRuntime::new(fake_claude_options(
                        &fake_claude,
                        &config_dir,
                    ))));
            },
        )
        .await
    }

    /// Starts the hub only, provisions the node `local` and writes its token, like
    /// `qarig up` does; start the node with [`TestCluster::spawn_node`].
    pub async fn start_hub_only(fake_codex: &Path, config: HubConfig) -> TestResult<Self> {
        Self::start_hub_prepared(fake_codex, None, config, |_| Ok(())).await
    }

    async fn start_hub_prepared(
        fake_codex: &Path,
        test_hub: Option<&Path>,
        config: HubConfig,
        prepare: impl FnOnce(&Path) -> TestResult,
    ) -> TestResult<Self> {
        let dir = tempfile::Builder::new().prefix("cc").tempdir()?;
        let root = dir.path();
        for sub in ["codex", "work", CLAUDE_DIR_NAME] {
            std::fs::create_dir_all(root.join(sub))?;
        }
        let home = root.join("home");
        // Private from the start, as `qarig init` creates it: the hub refuses to
        // restrict an existing directory holding files that are not qarig's.
        qarig_platform::create_private_dir(&home)?;
        prepare(&home)?;
        let token_file = node_data_dir(&home).join(NODE_TOKEN_FILE_NAME);
        let hub = match test_hub {
            None => RunningHub::InProcess(start_hub(&home, &config).await?),
            Some(test_hub) => {
                let config_file = root.join(HUB_PROCESS_CONFIG_FILE_NAME);
                std::fs::write(&config_file, toml::to_string(&config)?)?;
                RunningHub::Process(
                    spawn_hub_process(test_hub, &home, &config_file, Some(&token_file)).await?,
                )
            }
        };
        let proxy = match TcpProxy::start(hub.node_addr()).await {
            Ok(proxy) => proxy,
            Err(e) => {
                if let RunningHub::InProcess(hub) = hub {
                    let _ = hub.shutdown().await;
                }
                return Err(e);
            }
        };
        let cluster = Self {
            hub: Some(hub),
            test_hub: test_hub.map(Path::to_path_buf),
            node: None,
            config,
            proxy,
            fake_codex: fake_codex.to_path_buf(),
            dir,
        };
        // A hub process provisions the node itself, like `qarig up`.
        if let Some(RunningHub::InProcess(hub)) = &cluster.hub {
            let token = hub.provision_node(&NodeName::new(LOCAL_NODE_NAME)).await?;
            write_private_file(&token_file, token.expose().as_bytes())?;
        }
        Ok(cluster)
    }

    /// The running hub, when it runs in this process.
    pub fn hub(&self) -> TestResult<&HubHandle> {
        match self.running_hub()? {
            RunningHub::InProcess(hub) => Ok(hub),
            RunningHub::Process(_) => Err("the hub runs in a process of its own".into()),
        }
    }

    /// The process id of the running hub, when it runs in a process of its own.
    pub fn hub_pid(&self) -> TestResult<u32> {
        match self.running_hub()? {
            RunningHub::Process(hub) => Ok(hub.pid()),
            RunningHub::InProcess(_) => Err("the hub runs in this process".into()),
        }
    }

    fn running_hub(&self) -> TestResult<&RunningHub> {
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
        let base = format!("http://{}", self.running_hub()?.api_addr());
        Ok(Api::new(base, self.api_token()?))
    }

    /// Stops the hub (cleanly when `graceful`, otherwise like a crash: a hub process is
    /// killed hard; a hub in this process ends with [`HubHandle::crash`], so its node
    /// connections end without `hub_shutting_down` and nothing about them is recorded, but
    /// a database transaction in progress still completes) and starts it again on the same
    /// data directory. The node keeps running and reconnects through the proxy.
    pub async fn restart_hub(&mut self, graceful: bool) -> TestResult {
        self.stop_hub(graceful).await?;
        self.start_hub_again().await
    }

    /// Stops the hub like [`TestCluster::restart_hub`] without starting it again; the
    /// node keeps running and keeps trying to reconnect.
    pub async fn stop_hub(&mut self, graceful: bool) -> TestResult {
        match self.hub.take() {
            Some(RunningHub::InProcess(hub)) if graceful => hub.shutdown().await?,
            Some(RunningHub::InProcess(hub)) => hub.crash(),
            Some(RunningHub::Process(mut hub)) => {
                // Off the runtime: an in-process node keeps running meanwhile.
                tokio::task::spawn_blocking(move || {
                    if graceful {
                        hub.stop(PROCESS_STOP_TIMEOUT)
                    } else {
                        hub.kill()
                    }
                })
                .await??;
            }
            None => {}
        }
        self.proxy.drop_connections();
        Ok(())
    }

    /// Starts the hub again on the same data directory after [`TestCluster::stop_hub`],
    /// in this process or in a process of its own like before.
    pub async fn start_hub_again(&mut self) -> TestResult {
        let hub = match &self.test_hub {
            None => RunningHub::InProcess(start_hub(&self.data_dir(), &self.config).await?),
            Some(test_hub) => {
                let config_file = self.dir.path().join(HUB_PROCESS_CONFIG_FILE_NAME);
                RunningHub::Process(
                    spawn_hub_process(test_hub, &self.data_dir(), &config_file, None).await?,
                )
            }
        };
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
    /// [`test_node!`]), with the same configuration an in-process node would get, or with
    /// `node.toml` in its data directory when the test wrote one.
    pub fn spawn_node(&self, test_node: &Path) -> TestResult<NodeProcess> {
        self.spawn_node_with(test_node, &[])
    }

    /// Like [`TestCluster::spawn_node`], with environment variables of the node program, for
    /// example to isolate the git it runs from the user's configuration.
    pub fn spawn_node_with(
        &self,
        test_node: &Path,
        env: &[(&str, &Path)],
    ) -> TestResult<NodeProcess> {
        NodeProcess::spawn(
            test_node,
            &self.node_data_dir(),
            &self.node_url(),
            &self.fake_codex,
            &self.codex_home(),
            &self.workspace(),
            env,
        )
    }

    /// Writes `qarig.toml` in the data directory with the hub's actual ports, so that
    /// the CLI and `qarig mcp` with `QARIG_HOME` set to [`TestCluster::data_dir`]
    /// find the API. The running hub does not read the file.
    pub fn write_client_config(&self) -> TestResult {
        let hub = self.running_hub()?;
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

    /// qarig's data directory, which is the hub's.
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

    /// `CLAUDE_CONFIG_DIR` of the Claude Code runtime and `fake-claude`
    /// ([`TestCluster::start_with_claude`]).
    pub fn claude_config_dir(&self) -> PathBuf {
        self.dir.path().join(CLAUDE_DIR_NAME)
    }

    /// What `fake-claude` logged, one JSON value per line.
    pub fn fake_claude_log(&self) -> Vec<serde_json::Value> {
        std::fs::read_to_string(self.claude_config_dir().join(FAKE_CLAUDE_LOG_FILE_NAME))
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
            Some(RunningHub::InProcess(hub)) => hub.shutdown().await.map_err(Into::into),
            Some(RunningHub::Process(mut hub)) => {
                tokio::task::spawn_blocking(move || hub.stop(PROCESS_STOP_TIMEOUT)).await?
            }
            None => Ok(()),
        };
        node.and(hub)?;
        self.dir.close()?;
        Ok(())
    }
}

/// The binary `name` of this workspace in the directory of `next_to` (another binary of
/// the workspace, such as `env!("CARGO_BIN_EXE_qarig")`). Cargo only tells a crate's
/// integration tests where that crate's own binaries are; the `qarig` crate's tests
/// find `fake-codex` this way. It is built by `cargo test --workspace`, or by
/// `cargo build -p qarig-testkit --bins`.
pub fn workspace_binary(next_to: &Path, name: &str) -> TestResult<PathBuf> {
    let path = next_to.with_file_name(format!("{name}{}", std::env::consts::EXE_SUFFIX));
    if path.is_file() {
        Ok(path)
    } else {
        Err(format!(
            "{} is missing: run `cargo build -p qarig-testkit --bins` (or `cargo test --workspace`)",
            path.display()
        )
        .into())
    }
}

/// How long helpers wait for the system to reach a state.
pub const WAIT: Duration = Duration::from_secs(30);

/// The file in the cluster's directory with the hub configuration `test-hub` reads.
const HUB_PROCESS_CONFIG_FILE_NAME: &str = "hub.toml";

/// How long a hub process may take to shut down cleanly (the hub waits up to 10 s for each
/// of its background tasks).
const PROCESS_STOP_TIMEOUT: Duration = Duration::from_secs(30);

/// Starts `test-hub` off the runtime, so that an in-process node keeps running meanwhile.
async fn spawn_hub_process(
    test_hub: &Path,
    home: &Path,
    config_file: &Path,
    token_file: Option<&Path>,
) -> TestResult<HubProcess> {
    let (test_hub, home, config_file) = (
        test_hub.to_path_buf(),
        home.to_path_buf(),
        config_file.to_path_buf(),
    );
    let token_file = token_file.map(Path::to_path_buf);
    tokio::task::spawn_blocking(move || {
        HubProcess::spawn(&test_hub, &home, &config_file, token_file.as_deref())
    })
    .await?
}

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
