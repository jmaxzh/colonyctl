//! The hub's entry points: [`Hub::start`] with [`HubOptions`], and the [`HubHandle`]
//! it returns. `colonyctl up` and the end-to-end tests (`crates/colonyctl-testkit`)
//! start the hub through these and nothing else.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use colonyctl_platform::DataDirLock;
use colonyctl_protocol::api::routes::BOARD_LOGIN;

use colonyctl_protocol::config::HubConfig;
use colonyctl_protocol::ids::NodeName;
use colonyctl_protocol::node::NODE_WS_PATH;
use colonyctl_protocol::node::auth::NodeToken;

use tokio::task::JoinHandle;

use crate::HubError;
use crate::core::Core;

/// The name under which `colonyctl up` provisions its built-in local node. The hub
/// records the node with this name as the hub's own machine (`nodes.local = 1`), which
/// the scheduler ranks last (architecture §5).
pub const LOCAL_NODE_NAME: &str = "local";

/// What [`Hub::start`] needs.
///
/// The options are authoritative: `[hub] data_dir`, `api_port` and `node_port` in
/// `config` are not read by the hub; the binary turns them (and `COLONYCTL_HOME`) into
/// these options. Built with [`HubOptions::new`]; fields may be added without breaking
/// callers.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct HubOptions {
    /// The hub's data directory (`docs/development.md`, "Data directory";
    /// [`crate::layout`]). Created user-only if missing. Relative paths in `config` (agent
    /// instructions) are resolved against it, since `colonyctl.toml` lives there.
    pub data_dir: PathBuf,
    /// The parsed and validated `colonyctl.toml`.
    pub config: HubConfig,
    /// Where the API, the board and the MCP backend listen. Its IP must be `127.0.0.1`
    /// (the `Host` allow-list and the board's login link name it); port 0 picks a free
    /// port, which [`HubHandle::api_addr`] reports.
    pub api_addr: SocketAddr,
    /// Where the node protocol and the blob endpoint listen. A loopback address in M1a
    /// (nodes reach it through SSH reverse tunnels); port 0 picks a free port, which
    /// [`HubHandle::node_addr`] reports.
    pub node_addr: SocketAddr,
    /// Set for the first start after the data directory was restored from a backup
    /// (`colonyctl up --after-restore`): jobs from before the backup that may have run since
    /// are not run again (ADR 0025). Every start with it ends the jobs that are queued then,
    /// so it is not for ordinary starts.
    pub after_restore: bool,
    /// The `ssh` the hub runs for the tunnels to nodes with `[nodes.<name>] ssh`: the
    /// system's, found on `PATH`. Tests name a stand-in.
    pub ssh: PathBuf,
    /// How often the hub removes expired files and asks nodes for missing ones; an hour. A
    /// file is removed when two looks this far apart both find it expired. Shorter only in
    /// tests.
    pub files_interval: std::time::Duration,
}

impl HubOptions {
    /// Options for `data_dir` and `config`, listening on `127.0.0.1` at the ports from
    /// `[hub] api_port` and `node_port`.
    pub fn new(data_dir: impl Into<PathBuf>, config: HubConfig) -> Self {
        let loopback = IpAddr::V4(Ipv4Addr::LOCALHOST);
        Self {
            data_dir: data_dir.into(),
            api_addr: SocketAddr::new(loopback, config.hub.api_port),
            node_addr: SocketAddr::new(loopback, config.hub.node_port),
            config,
            after_restore: false,
            ssh: PathBuf::from("ssh"),
            files_interval: crate::blobs::HOUSEKEEPING,
        }
    }
}

/// The hub program. See [`Hub::start`].
#[derive(Debug)]
#[non_exhaustive]
pub struct Hub;

impl Hub {
    /// Starts the hub and returns once it serves requests:
    ///
    /// 1. creates the data directory (user-only) and takes its lock (`hub.lock`); fails
    ///    with [`colonyctl_platform::PlatformError::Locked`] if another hub holds it;
    /// 2. checks the configuration and builds every agent's snapshot (instructions files
    ///    and skill directories must exist);
    /// 3. opens `colonyctl.db` and applies migrations; creates the API token
    ///    (`api-token`) and the key files under `secrets/` if they are missing (existing
    ///    ones are kept, so clients keep working across restarts);
    /// 4. binds both listeners and starts serving the API, the board, the node protocol
    ///    and the scheduler, and keeps the SSH tunnels to the nodes, in background tasks on
    ///    the current Tokio runtime.
    ///
    /// Nothing is printed; the caller shows [`HubHandle::board_login_url`] if it wants to.
    pub async fn start(options: HubOptions) -> Result<HubHandle, HubError> {
        crate::startup::start(options).await
    }
}

/// A running hub. Dropping it without [`HubHandle::shutdown`] stops the background tasks
/// abruptly (like a crash, which the hub is built to survive); call `shutdown` to stop
/// cleanly. The handle is `Send + Sync`.
pub struct HubHandle {
    pub(crate) core: Arc<Core>,
    pub(crate) api_addr: SocketAddr,
    pub(crate) node_addr: SocketAddr,
    pub(crate) tasks: Vec<JoinHandle<()>>,
    pub(crate) lock: Option<DataDirLock>,
}

impl std::fmt::Debug for HubHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HubHandle")
            .field("api_addr", &self.api_addr)
            .field("node_addr", &self.node_addr)
            .field("data_dir", &self.core.data_dir)
            .finish_non_exhaustive()
    }
}

impl HubHandle {
    /// The address the API, the board and the MCP backend listen on (the actual port when
    /// the options asked for port 0).
    pub fn api_addr(&self) -> SocketAddr {
        self.api_addr
    }

    /// The address the node protocol listens on (the actual port when the options asked
    /// for port 0).
    pub fn node_addr(&self) -> SocketAddr {
        self.node_addr
    }

    /// The API's base URL, `http://127.0.0.1:<port>`.
    pub fn api_url(&self) -> String {
        format!("http://{}", self.api_addr)
    }

    /// The URL nodes dial, `ws://<node addr>/v1/node`. A node on the same machine (the
    /// built-in node of `colonyctl up`, the end-to-end tests) uses it as its `hub_url`.
    pub fn node_url(&self) -> String {
        format!("ws://{}{NODE_WS_PATH}", self.node_addr)
    }

    /// A fresh one-time board login link,
    /// `http://127.0.0.1:<port>/board/login?code=<code>` (api §2): random, single use,
    /// valid for 10 minutes. Every call creates a new code; earlier codes stay valid until
    /// used or expired.
    pub fn board_login_url(&self) -> Result<String, HubError> {
        if self.core.shutting_down() {
            return Err(HubError::ShutDown);
        }
        let code = crate::api::new_login_code(&self.core);
        Ok(format!("{}{BOARD_LOGIN}?code={code}", self.api_url()))
    }

    /// Creates the node `name` if it is unknown, and gives it a new token, revoking its
    /// previous one (a node connected with the old token is disconnected). Returns the
    /// token; the hub keeps only its id (`node_tokens`) and the derived key
    /// (`secrets/node-keys`), never the token itself, so the caller must hand it to the
    /// node now (for the built-in node of `colonyctl up`: written to
    /// `<data dir>/node/node-token`). The node named [`LOCAL_NODE_NAME`] is recorded as
    /// the hub's own machine.
    pub async fn provision_node(&self, name: &NodeName) -> Result<NodeToken, HubError> {
        if self.core.shutting_down() {
            return Err(HubError::ShutDown);
        }
        crate::nodes::provision(&self.core, name)
    }

    /// Stops the hub: stops accepting connections, sends `rejected hub_shutting_down` to
    /// connected nodes, finishes the transactions in flight, closes the database and
    /// releases the lock. Jobs keep their state; running attempts continue on their nodes
    /// and are reconciled when the hub starts again (protocol §7).
    pub async fn shutdown(mut self) -> Result<(), HubError> {
        self.core.begin_shutdown();
        for task in std::mem::take(&mut self.tasks) {
            match tokio::time::timeout(SHUTDOWN_TIMEOUT, task).await {
                Ok(_) => {}
                Err(_) => tracing::warn!("a hub task did not stop in time"),
            }
        }
        self.lock.take();
        Ok(())
    }
}

impl HubHandle {
    /// Ends the hub like a killed process, for tests of crash recovery: node
    /// connections end without `rejected hub_shutting_down` and without the
    /// disconnection being recorded, background tasks are aborted where they are, and the
    /// data directory lock is released. (A transaction in progress still completes: it
    /// runs synchronously.)
    #[doc(hidden)]
    pub fn crash(mut self) {
        self.core.crash();
        for task in std::mem::take(&mut self.tasks) {
            task.abort();
        }
        self.lock.take();
    }
}

/// How long [`HubHandle::shutdown`] waits for each background task.
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(10);

impl Drop for HubHandle {
    fn drop(&mut self) {
        if *self.core.crashed_rx().borrow() {
            return;
        }
        self.core.begin_shutdown();
        for task in &self.tasks {
            task.abort();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_send_sync<T: Send + Sync>() {}

    #[test]
    fn options_use_the_configured_ports_on_loopback() {
        assert_send_sync::<HubHandle>();
        let options = HubOptions::new("data", HubConfig::default());
        assert_eq!(options.api_addr.to_string(), "127.0.0.1:7600");
        assert_eq!(options.node_addr.to_string(), "127.0.0.1:7601");
    }
}
