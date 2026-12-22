//! The node program's entry points: [`Node::start`] with [`NodeOptions`], and the
//! [`NodeHandle`] it returns. `colonyctl up` (the built-in local node),
//! `colonyctl node run` and the end-to-end tests (`crates/colonyctl-testkit`) start the
//! node program through these and nothing else.

use std::path::PathBuf;

use colonyctl_protocol::config::NodeConfig;
use colonyctl_protocol::node::auth::NodeToken;
use colonyctl_runtimes::RuntimeRegistry;

use crate::NodeError;

/// What [`Node::start`] needs.
///
/// The options are authoritative: `[node] hub_url`, `token_file` and `data_dir` in
/// `config` are not read by the node program; the binary turns them into these options.
/// Built with [`NodeOptions::new`]; fields may be added without breaking callers.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct NodeOptions {
    /// The node's data directory, `<colonyctl data dir>/node`
    /// ([`crate::layout::node_data_dir`]). Created user-only if missing.
    pub data_dir: PathBuf,
    /// The hub's node protocol endpoint, for example `ws://127.0.0.1:7601/v1/node`
    /// (`HubHandle::node_url` for a node on the hub's machine).
    pub hub_url: String,
    /// The node token the hub created for this node (`HubHandle::provision_node`).
    pub token: NodeToken,
    /// The parsed and validated `node.toml`: policy, resources, limits.
    pub config: NodeConfig,
    /// The runtimes the node offers, usually
    /// [`colonyctl_runtimes::default_registry`]`(&config)`. The policy still applies:
    /// a registered runtime that `[policy] allowed_runtimes` does not list is refused.
    pub runtimes: RuntimeRegistry,
}

impl NodeOptions {
    /// Options with every field given.
    pub fn new(
        data_dir: impl Into<PathBuf>,
        hub_url: impl Into<String>,
        token: NodeToken,
        config: NodeConfig,
        runtimes: RuntimeRegistry,
    ) -> Self {
        Self {
            data_dir: data_dir.into(),
            hub_url: hub_url.into(),
            token,
            config,
            runtimes,
        }
    }
}

/// The node program. See [`Node::start`].
#[derive(Debug)]
#[non_exhaustive]
pub struct Node;

impl Node {
    /// Starts the node program and returns once its local state is ready:
    ///
    /// 1. creates the data directory (user-only) and takes its lock (`node.lock`); fails
    ///    with [`colonyctl_platform::PlatformError::Locked`] if another node program
    ///    holds it;
    /// 2. opens `node.db`, increments the stream generation and recovers attempts left
    ///    over from a crash (protocol §7.3: their process trees are ended and they are
    ///    reported `lost`);
    /// 3. detects the runtimes and starts, in background tasks on the current Tokio
    ///    runtime, the hub connection (handshake, outbox, heartbeats, reconnects with
    ///    backoff) and job execution.
    ///
    /// It does not wait for the hub: an unreachable hub is not an error, the node keeps
    /// reconnecting. Tests that need the node online poll the hub (`GET /api/v1/nodes`).
    pub async fn start(options: NodeOptions) -> Result<NodeHandle, NodeError> {
        let _ = options;
        Err(NodeError::NotImplemented("Node::start"))
    }
}

/// A running node program. Dropping it without [`NodeHandle::shutdown`] stops the
/// background tasks abruptly (like a crash, which the node is built to survive); call
/// `shutdown` to stop cleanly. The handle is `Send + Sync`.
#[derive(Debug)]
pub struct NodeHandle {
    _private: (),
}

impl NodeHandle {
    /// Stops the node program: closes the hub connection, ends the process trees of
    /// running attempts (which are then reported like after a crash, on the next start),
    /// commits the outbox and releases the lock.
    pub async fn shutdown(self) -> Result<(), NodeError> {
        Err(NodeError::NotImplemented("NodeHandle::shutdown"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_send_sync<T: Send + Sync>() {}

    #[test]
    fn handles_and_options_can_move_between_threads() {
        assert_send_sync::<NodeHandle>();
        assert_send_sync::<NodeOptions>();
    }
}
