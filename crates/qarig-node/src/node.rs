//! The node program's entry points: [`Node::start`] with [`NodeOptions`], and the
//! [`NodeHandle`] it returns. `qarig up` (the built-in local node),
//! `qarig node run` and the end-to-end tests (`crates/qarig-testkit`) start the
//! node program through these and nothing else.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use qarig_platform::DataDirLock;
use qarig_platform::lock::NODE_LOCK_FILE_NAME;
use qarig_protocol::config::NodeConfig;
use qarig_protocol::ids::BootId;
use qarig_protocol::node::auth::NodeToken;
use qarig_runtimes::{Redactor, RuntimeRegistry, SecretSource};
use tokio::sync::watch;
use tokio::task::JoinHandle;
use url::Url;

use crate::NodeError;
use crate::blob::BlobClient;
use crate::bundle;
use crate::cleanup;
use crate::connection::Connector;
use crate::context::Context;
use crate::db;
use crate::executor::Executor;
use crate::files;
use crate::otlp;
use crate::report;
use crate::secrets::{FileSecrets, SECRETS_FILE_NAME};
use crate::store::{OutboxLimits, Store};
use crate::worktree;
use crate::writer::EventQueue;

/// How long [`NodeHandle::shutdown`] waits for its tasks to let go of `node.db`.
const CLOSE_TIMEOUT: Duration = Duration::from_secs(5);
/// How often it looks.
const CLOSE_POLL: Duration = Duration::from_millis(5);

/// How the node finds out whether the machine's screen is locked: by asking the operating
/// system, or what a test says.
#[derive(Clone)]
pub struct ScreenLock(Arc<dyn Fn() -> Option<bool> + Send + Sync>);

impl ScreenLock {
    /// Asks `answer`; `None` when it cannot be told.
    pub fn new(answer: impl Fn() -> Option<bool> + Send + Sync + 'static) -> Self {
        Self(Arc::new(answer))
    }

    /// Whether the screen is locked now.
    pub fn locked(&self) -> Option<bool> {
        (self.0)()
    }
}

impl Default for ScreenLock {
    fn default() -> Self {
        Self::new(qarig_platform::screen_locked)
    }
}

impl std::fmt::Debug for ScreenLock {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ScreenLock")
    }
}

/// What [`Node::start`] needs.
///
/// The options are authoritative: `[node] hub_url`, `token_file` and `data_dir` in
/// `config` are not read by the node program; the binary turns them into these options.
/// Built with [`NodeOptions::new`]; fields may be added without breaking callers.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct NodeOptions {
    /// The node's data directory, `<qarig data dir>/node`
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
    /// [`qarig_runtimes::default_registry`]`(&config)`. The policy still applies:
    /// a registered runtime that `[policy] allowed_runtimes` does not list is refused.
    pub runtimes: RuntimeRegistry,
    /// Whether this is the hub's own node, which `qarig up` starts with a fresh token
    /// every time. Any other node keeps its token for as long as it is registered, so a
    /// different one means that the data directory was registered anew: what it holds for
    /// the earlier registration is not sent any more (protocol §3).
    pub hubs_own: bool,
    /// How often the node removes what is no longer needed; an hour. Something is removed for
    /// its age when two looks this far apart both find it old. Shorter only in tests.
    pub cleanup_interval: Duration,
    /// Whether the machine's screen is locked; the operating system knows. Tests say it, so that
    /// they do not depend on the machine they run on.
    pub screen_lock: ScreenLock,
    /// How often an agent that is missing or logged out is looked for again; a minute. Shorter
    /// only in tests.
    pub look_again: Duration,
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
            hubs_own: false,
            cleanup_interval: cleanup::INTERVAL,
            screen_lock: ScreenLock::default(),
            look_again: crate::connection::UNUSABLE_INTERVAL,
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
    ///    with [`qarig_platform::PlatformError::Locked`] if another node program
    ///    holds it;
    /// 2. opens `node.db`, increments the stream generation and recovers attempts left
    ///    over from a crash (protocol §7.3: their process trees are ended and they are
    ///    reported `lost`; git processes of unfinished worktrees are ended), and removes
    ///    cached skill bundles no job directory uses;
    /// 3. starts the telemetry receiver on `127.0.0.1` unless `[node] telemetry = false`
    ///    (if it cannot bind, jobs run without telemetry), and the service agents report
    ///    the results of checks to (if it cannot bind, the node takes no job with checks);
    /// 4. detects the runtimes and starts, in background tasks on the current Tokio
    ///    runtime, the hub connection (handshake, outbox, heartbeats, reconnects with
    ///    backoff), job execution and, at once and every hour, the removal of worktrees and
    ///    job directories that are no longer needed.
    ///
    /// It does not wait for the hub: an unreachable hub is not an error, the node keeps
    /// reconnecting. Tests that need the node online poll the hub (`GET /api/v1/nodes`).
    pub async fn start(options: NodeOptions) -> Result<NodeHandle, NodeError> {
        let NodeOptions {
            data_dir,
            hub_url,
            token,
            config,
            runtimes,
            hubs_own,
            cleanup_interval,
            screen_lock,
            look_again,
        } = options;
        let url = Url::parse(&hub_url)
            .map_err(|e| NodeError::InvalidOptions(format!("hub_url `{hub_url}`: {e}")))?;
        if url.scheme() != "ws" {
            return Err(NodeError::InvalidOptions(format!(
                "hub_url `{hub_url}` must be a ws:// URL (TLS comes after v0.1)"
            )));
        }
        config
            .validate()
            .map_err(|e| NodeError::InvalidOptions(e.to_string()))?;
        if !data_dir.is_absolute() {
            return Err(NodeError::InvalidOptions(format!(
                "data_dir `{}` must be an absolute path",
                data_dir.display()
            )));
        }

        qarig_platform::create_private_dir(&data_dir)?;
        let lock = DataDirLock::acquire(&data_dir, NODE_LOCK_FILE_NAME)?;
        let conn = db::open(&data_dir.join(db::DB_FILE_NAME))?;
        let boot_id = qarig_platform::boot_id().unwrap_or_else(|e| {
            tracing::warn!(error = %e, "the boot id cannot be read");
            "unknown".to_owned()
        });
        let redactor = Redactor::default();
        // Every value of the secrets file is masked, referenced or not.
        match FileSecrets::load(&data_dir.join(SECRETS_FILE_NAME)) {
            Ok(secrets) => {
                for name in secrets.names() {
                    if let Some(value) = secrets.secret(name) {
                        redactor.add(&value);
                    }
                }
            }
            Err(e) => tracing::warn!(error = %e, "the secrets file cannot be read"),
        }
        let limits = OutboxLimits {
            max_bytes: config.node.max_outbox_bytes,
            min_free_disk: config.node.min_free_disk_bytes,
            disk_path: Some(data_dir.clone()),
        };
        let store = Arc::new(Store::open(conn, BootId::new(boot_id), redactor, limits)?);
        let (events, writer) = EventQueue::start(store.clone());
        let blobs = BlobClient::new(&url);
        let telemetry = config.node.telemetry;
        let mut ctx = Context::new(store.clone(), events, config, data_dir, runtimes, blobs)
            .with_screen_lock(screen_lock)
            .with_commands(hubs_own);
        if telemetry {
            match otlp::Receiver::start(ctx.events.clone(), store, ctx.account_hmac_key.clone())
                .await
            {
                Ok(receiver) => ctx = ctx.with_telemetry(receiver),
                // Jobs run without telemetry, as with `telemetry = false`.
                Err(e) => tracing::warn!(error = %e, "the telemetry receiver cannot start"),
            }
        }
        match report::Server::start().await {
            Ok(reports) => ctx = ctx.with_reports(reports),
            // The hub then gives this node no job with checks.
            Err(e) => tracing::warn!(error = %e, "the report service cannot start"),
        }
        let ctx = Arc::new(ctx);
        let executor = Executor::new(ctx.clone());
        executor.recover().await;
        worktree::end_recorded_git(&ctx.store).await;
        ctx.events.flush().await;
        match ctx.store.claim(token.id().as_str(), hubs_own) {
            Ok(None) => {}
            Ok(Some(dropped)) => tracing::warn!(
                dropped,
                "this data directory was registered under another name or with another hub before: \
                 starting afresh; events not sent to the earlier registration are dropped"
            ),
            // Sending them under another identity is what must not happen.
            Err(e) => return Err(e.into()),
        }
        // Before any attempt is prepared, so no bundle is in use yet.
        match bundle::prune(&ctx.data_dir) {
            Ok(0) => {}
            Ok(removed) => tracing::info!(removed, "removed skill bundles no job directory uses"),
            Err(e) => tracing::warn!(error = %e, "cannot clean the skill bundle cache"),
        }

        if let Err(e) = files::forget_incoming(&ctx.data_dir) {
            tracing::warn!(error = %e, "cannot remove code that arrived for an earlier job");
        }

        // In the background: deleting a worktree with build output takes a while. A job that
        // needs a directory being cleaned waits for it.
        executor.spawn(cleanup::run(
            ctx.clone(),
            executor.clone(),
            cleanup_interval,
        ));

        let (shutdown, shutdown_rx) = watch::channel(false);
        let connector = Connector::new(ctx.clone(), executor.clone(), url, token, look_again);
        let connection = tokio::spawn(connector.run(shutdown_rx));
        Ok(NodeHandle {
            shutdown,
            connection: Some(connection),
            writer: Some(writer),
            executor: Some(executor),
            ctx: Some(ctx),
            lock: Some(lock),
        })
    }
}

/// A running node program. Dropping it without [`NodeHandle::shutdown`] stops the
/// background tasks abruptly (like a crash, which the node is built to survive); call
/// `shutdown` to stop cleanly. The handle is `Send + Sync`.
#[derive(Debug)]
pub struct NodeHandle {
    shutdown: watch::Sender<bool>,
    connection: Option<JoinHandle<()>>,
    writer: Option<JoinHandle<()>>,
    executor: Option<Arc<Executor>>,
    ctx: Option<Arc<Context>>,
    lock: Option<DataDirLock>,
}

impl NodeHandle {
    /// Prepares a stop that interrupts no job: if no attempt is being prepared or runs, the
    /// node takes no new one from now on (it rejects them as `draining`, so the hub tries
    /// again later) until it is shut down. Otherwise nothing changes, and the error is how
    /// many attempts there are.
    pub fn close_if_idle(&self) -> Result<(), usize> {
        self.executor
            .as_ref()
            .map_or(Ok(()), |executor| executor.close_if_idle())
    }

    /// Stops the node program: closes the hub connection, ends the process trees of
    /// running attempts (which are then reported like after a crash, on the next start),
    /// stops the telemetry receiver, commits the outbox, closes `node.db` and releases the
    /// lock.
    pub async fn shutdown(mut self) -> Result<(), NodeError> {
        self.shutdown.send_replace(true);
        if let Some(connection) = self.connection.take() {
            let _ = connection.await;
        }
        if let Some(executor) = self.executor.take() {
            executor.shutdown();
        }
        let mut store = None;
        if let Some(ctx) = self.ctx.take() {
            if let Some(telemetry) = &ctx.telemetry {
                telemetry.shutdown();
            }
            if let Some(reports) = &ctx.reports {
                reports.shutdown();
            }
            ctx.events.flush().await;
            store = Some(ctx.store.clone());
        }
        // The writer ends once the last queue clone is gone (attempt tasks were aborted).
        if let Some(writer) = self.writer.take() {
            writer.abort();
            let _ = writer.await;
        }
        if let Some(store) = store {
            close(store).await;
        }
        self.lock.take();
        Ok(())
    }
}

/// Closes `node.db`. Aborted tasks are dropped a little later, on other threads: the last of
/// them would close the database after the node stopped and gave up its lock. So this waits
/// until nothing else uses it, and closes it here.
async fn close(store: Arc<Store>) {
    let deadline = tokio::time::Instant::now() + CLOSE_TIMEOUT;
    while Arc::strong_count(&store) > 1 {
        if tokio::time::Instant::now() >= deadline {
            tracing::warn!("a task of the node did not end in time; its database stays open");
            break;
        }
        tokio::time::sleep(CLOSE_POLL).await;
    }
}

impl Drop for NodeHandle {
    fn drop(&mut self) {
        self.shutdown.send_replace(true);
        if let Some(connection) = self.connection.take() {
            connection.abort();
        }
        if let Some(executor) = self.executor.take() {
            executor.shutdown();
        }
        if let Some(telemetry) = self.ctx.as_ref().and_then(|ctx| ctx.telemetry.as_ref()) {
            telemetry.shutdown();
        }
        if let Some(writer) = self.writer.take() {
            writer.abort();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Something a task holds that takes a while to be dropped.
    struct SlowToDrop {
        _ctx: Arc<Context>,
    }

    impl Drop for SlowToDrop {
        fn drop(&mut self) {
            std::thread::sleep(Duration::from_millis(300));
        }
    }

    /// The next program may open the database as soon as the lock is free.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_stopped_node_has_closed_its_database() {
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let mut config = NodeConfig::default();
        config.policy.workspace_roots = vec![dir.path().to_path_buf()];
        let mut options = NodeOptions::new(
            dir.path().join("node"),
            "ws://127.0.0.1:9/v1/node",
            NodeToken::generate(),
            config,
            RuntimeRegistry::new(),
        );
        // Not of the machine the test runs on.
        options.screen_lock = ScreenLock::new(|| Some(false));
        let node = Node::start(options).await.unwrap_or_else(|e| panic!("{e}"));
        let (Some(ctx), Some(executor)) = (node.ctx.clone(), node.executor.clone()) else {
            panic!("the node does not run");
        };
        let store = Arc::downgrade(&ctx.store);
        let (started, running) = tokio::sync::oneshot::channel();
        executor.spawn(async move {
            let _held = SlowToDrop { _ctx: ctx };
            let _ = started.send(());
            std::future::pending::<()>().await;
        });
        drop(executor);
        running.await.unwrap_or_else(|e| panic!("{e}"));

        node.shutdown().await.unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(store.strong_count(), 0, "node.db is still open");
    }

    fn assert_send_sync<T: Send + Sync>() {}

    #[test]
    fn handles_and_options_can_move_between_threads() {
        assert_send_sync::<NodeHandle>();
        assert_send_sync::<NodeOptions>();
    }
}
