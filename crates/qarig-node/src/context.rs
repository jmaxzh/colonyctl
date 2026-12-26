//! What the node program's parts share: the store, the event writer, the configuration,
//! the runtimes, the hub's blob endpoint, the skill bundle cache, the telemetry receiver and
//! the hub's account HMAC key.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError, RwLock};

use qarig_protocol::config::NodeConfig;
use qarig_protocol::domain::RuntimeId;
use qarig_protocol::node::auth::AccountHmacKey;
use qarig_protocol::usage::RateLimitSnapshot;
use qarig_runtimes::{Redactor, RuntimeInfo, RuntimeRegistry};
use tokio::sync::Notify;

use crate::node::ScreenLock;

use crate::blob::BlobClient;
use crate::bundle::BundleCache;
use crate::layout::WORKTREES_DIR_NAME;
use crate::otlp;
use crate::quota;
use crate::report;
use crate::repos::Git;
use crate::store::Store;
use crate::worktree::Worktrees;
use crate::writer::EventQueue;

/// Shared state of one node program.
#[derive(Debug)]
pub(crate) struct Context {
    /// `node.db`.
    pub store: Arc<Store>,
    /// Batched commits to the outbox.
    pub events: EventQueue,
    /// `node.toml`.
    pub config: NodeConfig,
    /// The node's data directory.
    pub data_dir: PathBuf,
    /// The runtimes the node offers.
    pub runtimes: RuntimeRegistry,
    /// Whether commands may run without an agent on this machine.
    pub commands: bool,
    /// The hub's blob endpoint.
    pub blobs: BlobClient,
    /// The telemetry receiver, unless `[node] telemetry = false` or it could not start.
    pub telemetry: Option<Arc<otlp::Receiver>>,
    /// The service agents report the results of checks to, unless it could not start.
    pub reports: Option<Arc<report::Server>>,
    /// The hub's key for account HMACs (`welcome.accountHmacKey`), shared with the
    /// telemetry receiver; `None` until a hub of protocol 1.1 sent one.
    pub account_hmac_key: Arc<RwLock<Option<AccountHmacKey>>>,
    /// Verified skill bundles, by digest (`bundles/` in the data directory).
    pub bundles: BundleCache,
    /// Runs git and guards the worktrees and job directories.
    pub worktrees: Worktrees,
    /// What the runtimes reported when last detected.
    detected: RwLock<Vec<RuntimeInfo>>,
    /// The latest quota snapshot per runtime and limit.
    rate_limits: Mutex<quota::RateLimits>,
    /// An attempt ended: its account's quota is read again ([`quota::keep_fresh`]).
    pub attempt_ended: Notify,
    /// The hub should hear the news before the next heartbeat is due.
    pub heartbeat_due: Notify,
    /// What the node offers changed: `node_info` is sent again.
    pub info_due: Notify,
    /// Asks whether the machine's screen is locked.
    pub screen_lock: ScreenLock,
}

impl Context {
    pub fn new(
        store: Arc<Store>,
        events: EventQueue,
        config: NodeConfig,
        data_dir: PathBuf,
        runtimes: RuntimeRegistry,
        blobs: BlobClient,
    ) -> Self {
        let worktree_root = config
            .node
            .worktree_root
            .clone()
            .unwrap_or_else(|| data_dir.join(WORKTREES_DIR_NAME));
        Self {
            store,
            events,
            config,
            worktrees: Worktrees::new(worktree_root, Git::default()),
            bundles: BundleCache::new(&data_dir),
            data_dir,
            runtimes,
            commands: false,
            blobs,
            telemetry: None,
            reports: None,
            account_hmac_key: Arc::new(RwLock::new(None)),
            detected: RwLock::new(Vec::new()),
            rate_limits: Mutex::new(BTreeMap::new()),
            attempt_ended: Notify::new(),
            heartbeat_due: Notify::new(),
            info_due: Notify::new(),
            screen_lock: ScreenLock::default(),
        }
    }

    /// Uses `receiver` for the attempts' telemetry; it shares `account_hmac_key`.
    pub fn with_telemetry(mut self, receiver: Arc<otlp::Receiver>) -> Self {
        self.telemetry = Some(receiver);
        self
    }

    /// Uses `reports` for jobs with checks.
    pub fn with_reports(mut self, reports: Arc<report::Server>) -> Self {
        self.reports = Some(reports);
        self
    }

    /// Lets commands run, if the owner allows it: on the hub's own machine only when it says so
    /// for that one.
    pub fn with_commands(mut self, hubs_own: bool) -> Self {
        let policy = &self.config.policy;
        self.commands = policy.allow_commands && (!hubs_own || policy.allow_commands_on_hub);
        self
    }

    /// Asks `screen_lock` instead of the operating system.
    pub fn with_screen_lock(mut self, screen_lock: ScreenLock) -> Self {
        self.screen_lock = screen_lock;
        self
    }

    /// Whether the machine's desktop cannot be used, because its screen is locked.
    pub fn screen_locked(&self) -> bool {
        self.screen_lock.locked() == Some(true)
    }

    /// Records the account HMAC key of the hub just connected (`None` from a hub of 1.0).
    pub fn set_account_hmac_key(&self, key: Option<AccountHmacKey>) {
        *self
            .account_hmac_key
            .write()
            .unwrap_or_else(PoisonError::into_inner) = key;
    }

    /// Whether the disk of `dir` has less free space than the node keeps (`[node]
    /// min_free_disk_bytes`).
    pub fn disk_low(&self, dir: &Path) -> bool {
        let min_free = self.config.node.min_free_disk_bytes;
        min_free > 0 && qarig_platform::free_disk_bytes(dir).is_ok_and(|free| free < min_free)
    }

    /// The redactor every event and archive is masked with.
    pub fn redactor(&self) -> &Redactor {
        self.store.redactor()
    }

    /// Detects every runtime again; returns whether the result changed.
    pub async fn detect_runtimes(&self) -> bool {
        let infos = self.runtimes.detect_all().await;
        let mut detected = self
            .detected
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        let changed = *detected != infos;
        *detected = infos;
        changed
    }

    /// The runtimes as last detected.
    pub fn detected(&self) -> Vec<RuntimeInfo> {
        self.detected
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Merges a quota snapshot that a session reported into what is known, for heartbeats, and
    /// returns the result. Agents report sparsely: what a snapshot leaves out is not cleared
    /// (`quota::merge`).
    pub fn note_rate_limit(&self, snapshot: RateLimitSnapshot) -> RateLimitSnapshot {
        let mut known = self
            .rate_limits
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        quota::merge(&mut known, snapshot)
    }

    /// Replaces what is known of `runtime`'s quota with a complete reading.
    pub fn set_rate_limits(&self, runtime: &RuntimeId, windows: Vec<RateLimitSnapshot>) {
        let runtime = runtime.to_string();
        let mut known = self
            .rate_limits
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        known.retain(|(of, _), _| *of != runtime);
        for window in windows {
            known.insert((runtime.clone(), window.limit_id.clone()), window);
        }
    }

    /// The latest quota snapshot of each window of `runtime`'s account, for
    /// `job_started.quotaStart` and `job_finished.quotaEnd`; `None` when the node holds
    /// none.
    pub fn rate_limits_of(&self, runtime: &RuntimeId) -> Option<Vec<RateLimitSnapshot>> {
        let snapshots: Vec<RateLimitSnapshot> = self
            .rate_limits
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .values()
            .filter(|snapshot| snapshot.runtime == *runtime)
            .cloned()
            .collect();
        (!snapshots.is_empty()).then_some(snapshots)
    }

    /// The latest quota snapshots.
    pub fn rate_limits(&self) -> Vec<RateLimitSnapshot> {
        self.rate_limits
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .values()
            .cloned()
            .collect()
    }
}
