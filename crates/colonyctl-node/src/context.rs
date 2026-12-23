//! What the node program's parts share: the store, the event writer, the configuration,
//! the runtimes, the hub's blob endpoint and the skill bundle cache.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError, RwLock};

use colonyctl_protocol::config::NodeConfig;
use colonyctl_protocol::usage::RateLimitSnapshot;
use colonyctl_runtimes::{Redactor, RuntimeInfo, RuntimeRegistry};

use crate::blob::BlobClient;
use crate::bundle::BundleCache;
use crate::store::Store;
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
    /// The hub's blob endpoint.
    pub blobs: BlobClient,
    /// Verified skill bundles, by digest (`bundles/` in the data directory).
    pub bundles: BundleCache,
    /// What the runtimes reported when last detected.
    detected: RwLock<Vec<RuntimeInfo>>,
    /// The latest quota snapshot per runtime and limit.
    rate_limits: Mutex<BTreeMap<(String, String), RateLimitSnapshot>>,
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
        Self {
            store,
            events,
            config,
            bundles: BundleCache::new(&data_dir),
            data_dir,
            runtimes,
            blobs,
            detected: RwLock::new(Vec::new()),
            rate_limits: Mutex::new(BTreeMap::new()),
        }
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

    /// Records a quota snapshot for heartbeats.
    pub fn note_rate_limit(&self, snapshot: RateLimitSnapshot) {
        let key = (snapshot.runtime.to_string(), snapshot.limit_id.clone());
        self.rate_limits
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(key, snapshot);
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
