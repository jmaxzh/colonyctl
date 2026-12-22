//! The runtimes available on a node, keyed by [`RuntimeId`].

use std::collections::BTreeMap;
use std::sync::Arc;

use colonyctl_protocol::domain::RuntimeId;

use crate::RuntimeError;
use crate::info::RuntimeInfo;
use crate::runtime::Runtime;

/// The runtimes a node can drive. ACP agents are registered one per agent name
/// (`acp:gemini`, `acp:other`), each with its own id.
#[derive(Clone, Default)]
pub struct RuntimeRegistry {
    runtimes: BTreeMap<RuntimeId, Arc<dyn Runtime>>,
}

impl std::fmt::Debug for RuntimeRegistry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_set().entries(self.runtimes.keys()).finish()
    }
}

impl RuntimeRegistry {
    /// An empty registry.
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds a runtime under its [`Runtime::id`]. Returns the runtime it replaced, if any.
    pub fn register(&mut self, runtime: Arc<dyn Runtime>) -> Option<Arc<dyn Runtime>> {
        self.runtimes.insert(runtime.id(), runtime)
    }

    /// The runtime for `id`.
    pub fn get(&self, id: &RuntimeId) -> Option<Arc<dyn Runtime>> {
        self.runtimes.get(id).cloned()
    }

    /// The runtime for `id`, or [`RuntimeError::UnknownRuntime`].
    pub fn require(&self, id: &RuntimeId) -> Result<Arc<dyn Runtime>, RuntimeError> {
        self.get(id)
            .ok_or_else(|| RuntimeError::UnknownRuntime(id.clone()))
    }

    /// The registered ids, sorted.
    pub fn ids(&self) -> impl Iterator<Item = &RuntimeId> {
        self.runtimes.keys()
    }

    /// How many runtimes are registered.
    pub fn len(&self) -> usize {
        self.runtimes.len()
    }

    /// Whether none are registered.
    pub fn is_empty(&self) -> bool {
        self.runtimes.is_empty()
    }

    /// Detects every registered runtime, in id order.
    pub async fn detect_all(&self) -> Vec<RuntimeInfo> {
        let mut infos = Vec::with_capacity(self.runtimes.len());
        for runtime in self.runtimes.values() {
            infos.push(runtime.detect().await);
        }
        infos
    }
}
