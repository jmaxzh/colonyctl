//! The hub's entry points: [`Hub::start`] with [`HubOptions`], and the [`HubHandle`]
//! it returns. `colonyctl up` and the end-to-end tests (`crates/colonyctl-testkit`)
//! start the hub through these and nothing else.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;

use colonyctl_protocol::config::HubConfig;
use colonyctl_protocol::ids::NodeName;
use colonyctl_protocol::node::NODE_WS_PATH;
use colonyctl_protocol::node::auth::NodeToken;

use crate::HubError;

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
    /// 2. opens `colonyctl.db` and applies migrations; creates the API token
    ///    (`api-token`) and the key files under `secrets/` if they are missing (existing
    ///    ones are kept, so clients keep working across restarts);
    /// 3. binds both listeners and starts serving the API, the board, the node protocol
    ///    and the scheduler in background tasks on the current Tokio runtime.
    ///
    /// Nothing is printed; the caller shows [`HubHandle::board_login_url`] if it wants to.
    pub async fn start(options: HubOptions) -> Result<HubHandle, HubError> {
        let _ = options;
        Err(HubError::NotImplemented("Hub::start"))
    }
}

/// A running hub. Dropping it without [`HubHandle::shutdown`] stops the background tasks
/// abruptly (like a crash, which the hub is built to survive); call `shutdown` to stop
/// cleanly. The handle is `Send + Sync`.
#[derive(Debug)]
pub struct HubHandle {
    api_addr: SocketAddr,
    node_addr: SocketAddr,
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
        Err(HubError::NotImplemented("HubHandle::board_login_url"))
    }

    /// Creates the node `name` if it is unknown, and gives it a new token, revoking its
    /// previous one (a node connected with the old token is disconnected). Returns the
    /// token; the hub keeps only its id (`node_tokens`) and the derived key
    /// (`secrets/node-keys`), never the token itself, so the caller must hand it to the
    /// node now (for the built-in node of `colonyctl up`: written to
    /// `<data dir>/node/node-token`). The node named [`LOCAL_NODE_NAME`] is recorded as
    /// the hub's own machine.
    pub async fn provision_node(&self, name: &NodeName) -> Result<NodeToken, HubError> {
        let _ = name;
        Err(HubError::NotImplemented("HubHandle::provision_node"))
    }

    /// Stops the hub: stops accepting connections, sends `rejected hub_shutting_down` to
    /// connected nodes, finishes the transactions in flight, closes the database and
    /// releases the lock. Jobs keep their state; running attempts continue on their nodes
    /// and are reconciled when the hub starts again (protocol §7).
    pub async fn shutdown(self) -> Result<(), HubError> {
        Err(HubError::NotImplemented("HubHandle::shutdown"))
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
        let handle = HubHandle {
            api_addr: options.api_addr,
            node_addr: options.node_addr,
        };
        assert_eq!(handle.api_url(), "http://127.0.0.1:7600");
        assert_eq!(handle.node_url(), "ws://127.0.0.1:7601/v1/node");
    }
}
