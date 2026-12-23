//! The runtimes available on a node, keyed by [`RuntimeId`].

use std::collections::BTreeMap;
use std::sync::Arc;

use colonyctl_protocol::config::NodeConfig;
use colonyctl_protocol::domain::RuntimeId;

use crate::RuntimeError;
use crate::claude::{ClaudeCodeRuntime, ClaudeOptions};
use crate::codex::{CodexOptions, CodexRuntime};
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

/// The runtimes a node offers by default: every runtime its policy
/// (`[policy] allowed_runtimes` in `node.toml`) allows and this build implements, with
/// default options: Codex and Claude Code detected as the user runs them, or the
/// executables set in `[runtimes.codex] executable` and `[runtimes.claude-code]
/// executable`. Allowed runtimes this build does not implement yet (ACP agents until M3)
/// are left out, so the node does not report them.
///
/// Tests and the binary may build a [`RuntimeRegistry`] themselves instead, for example
/// with a [`CodexRuntime`] pointed at the `fake-codex` test double.
pub fn default_registry(config: &NodeConfig) -> RuntimeRegistry {
    let mut registry = RuntimeRegistry::new();
    for runtime in &config.policy.allowed_runtimes {
        match runtime {
            RuntimeId::Codex => {
                registry.register(Arc::new(CodexRuntime::new(codex_options(config))));
            }
            RuntimeId::ClaudeCode => {
                registry.register(Arc::new(ClaudeCodeRuntime::new(claude_options(config))));
            }
            RuntimeId::Acp(_) => {}
        }
    }
    registry
}

/// The options the node finds Codex with: the executable set in `[runtimes.codex]
/// executable`, otherwise Codex as the user runs it. `colonyctl doctor` uses the same.
pub fn codex_options(config: &NodeConfig) -> CodexOptions {
    let options = CodexOptions::new();
    match &config.runtimes.codex.executable {
        Some(executable) => options.with_executable(executable),
        None => options,
    }
}

/// The options the node finds Claude Code with: the executable set in
/// `[runtimes.claude-code] executable`, otherwise the `claude` the user installed.
/// `colonyctl doctor` uses the same.
pub fn claude_options(config: &NodeConfig) -> ClaudeOptions {
    let options = ClaudeOptions::new();
    match &config.runtimes.claude_code.executable {
        Some(executable) => options.with_executable(executable),
        None => options,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_registry_follows_the_policy() {
        let mut config = NodeConfig::default();
        assert!(default_registry(&config).is_empty());
        config.policy.allowed_runtimes = vec![
            RuntimeId::Codex,
            RuntimeId::ClaudeCode,
            RuntimeId::Acp("gemini".into()),
        ];
        // Building the registry runs nothing.
        let registry = default_registry(&config);
        assert_eq!(
            registry.ids().collect::<Vec<_>>(),
            vec![&RuntimeId::Codex, &RuntimeId::ClaudeCode]
        );
    }

    #[tokio::test]
    async fn the_configured_codex_executable_is_used() {
        let mut config = NodeConfig::default();
        config.policy.allowed_runtimes = vec![RuntimeId::Codex];
        let missing = std::env::temp_dir()
            .join("colonyctl-missing")
            .join("codex.exe");
        config.runtimes.codex.executable = Some(missing.clone());
        let codex = default_registry(&config)
            .require(&RuntimeId::Codex)
            .unwrap_or_else(|e| panic!("{e}"));
        let info = codex.detect().await;
        assert!(!info.installed);
        assert!(
            info.warnings.iter().any(|w| w.contains("codex.exe")),
            "{:?}",
            info.warnings
        );
    }

    /// A configured `claude` that does not exist is reported; no other `claude` (such as
    /// one on this machine's `PATH`) is run.
    #[tokio::test]
    async fn the_configured_claude_executable_is_used() {
        let mut config = NodeConfig::default();
        config.policy.allowed_runtimes = vec![RuntimeId::ClaudeCode];
        let missing = std::env::temp_dir()
            .join("colonyctl-missing")
            .join("claude.exe");
        config.runtimes.claude_code.executable = Some(missing);
        let claude = default_registry(&config)
            .require(&RuntimeId::ClaudeCode)
            .unwrap_or_else(|e| panic!("{e}"));
        let info = claude.detect().await;
        assert!(!info.installed);
        assert!(
            info.warnings.iter().any(|w| w.contains("claude.exe")),
            "{:?}",
            info.warnings
        );
    }
}
