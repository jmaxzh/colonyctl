//! What the node tells the hub about itself: `node_info`, heartbeats and probe results
//! (`docs/protocol.md` §8.1). None of them is queued: only the latest is sent.

use qarig_platform::paths;
use qarig_protocol::Timestamp;
use qarig_protocol::config::{McpCommandRule, NodeConfig};
use qarig_protocol::domain::Platform;
use qarig_protocol::ids::ResourceName;
use qarig_protocol::node::{
    Heartbeat, NodeInfo, OsInfo, Probe, ProbeResult, ProtocolVersion, RepoInfo, ResourceInfo,
    ResourceState, ResourceStatus, RuntimeInfo, Software,
};

use crate::context::Context;
use crate::executor::Executor;
use crate::policy;

/// The node program's name and version.
pub(crate) fn software() -> Software {
    Software {
        name: "qarig".to_owned(),
        version: env!("CARGO_PKG_VERSION").to_owned(),
    }
}

/// What the node offers and allows, as a hub of the negotiated version `protocol` may
/// read it ([`mcp_commands_for`]).
pub(crate) fn node_info(ctx: &Context, protocol: Option<ProtocolVersion>) -> NodeInfo {
    let config = &ctx.config;
    NodeInfo {
        software: software(),
        os: OsInfo {
            platform: Platform::current(),
            name: std::env::consts::OS.to_owned(),
            version: String::new(),
            arch: std::env::consts::ARCH.to_owned(),
        },
        interactive_session: qarig_platform::interactive_session(),
        runtimes: wire_runtimes(ctx),
        resources: config
            .resources
            .iter()
            .map(|(name, def)| ResourceInfo {
                name: name.clone(),
                description: def.description.clone(),
            })
            .collect(),
        labels: config.node.labels.clone(),
        max_parallel: config.node.max_parallel,
        allowed_runtimes: config.policy.allowed_runtimes.clone(),
        max_permissions: config.policy.max_permissions,
        accepts_inline_definitions: config.policy.accept_inline_definitions,
        mcp_commands: mcp_commands_for(config, protocol),
        mcp_urls: config.policy.mcp_urls.clone(),
        mcp_secrets: config.policy.mcp_secrets.clone(),
        workspace_roots: policy::workspace_roots(config, &ctx.worktrees.root)
            // The hub compares these lexically with the paths dispatchers send, so they go
            // out in plain form (never Windows' internal `\\?\` form).
            .map(|root| {
                let resolved = paths::resolve(&root).unwrap_or(root);
                paths::plain(&resolved).to_string_lossy().into_owned()
            })
            .collect(),
        repos: config
            .repos
            .keys()
            .map(|name| RepoInfo { name: name.clone() })
            .collect(),
        user_plugins: config.policy.allow_user_plugins,
        checks: ctx.reports.is_some(),
        continues: true,
        files: true,
        commands: ctx.commands,
    }
}

/// The runtimes as last detected, each with what the node can do with it
/// ([`qarig_runtimes::Runtime::capabilities`]). A hub of 1.0 ignores the field.
fn wire_runtimes(ctx: &Context) -> Vec<RuntimeInfo> {
    ctx.detected()
        .iter()
        .map(|info| {
            let mut wire = info.to_wire();
            wire.capabilities = ctx
                .runtimes
                .get(&info.runtime)
                .map(|runtime| runtime.capabilities());
            wire
        })
        .collect()
}

/// `[policy] mcp_commands` as a hub of the negotiated version `protocol` reads them: array
/// entries only from 1.1 on (`docs/protocol.md` §5.1). `authenticate` carries them before
/// the version is negotiated, and a hub of 1.0 could not read the frame; without them it
/// believes those commands are not allowed, which is the safe side.
pub(crate) fn mcp_commands_for(
    config: &NodeConfig,
    protocol: Option<ProtocolVersion>,
) -> Vec<McpCommandRule> {
    let prefixes = protocol.is_some_and(|v| v >= ProtocolVersion::new(1, 1));
    config
        .policy
        .mcp_commands
        .iter()
        .filter(|entry| prefixes || matches!(entry, McpCommandRule::Command(_)))
        .cloned()
        .collect()
}

/// What a desktop resource says while nobody could work with it.
pub(crate) const SCREEN_LOCKED: &str = "the screen is locked";

/// The state of every declared resource as far as the node knows without probing: held
/// by an attempt, busy while an ended attempt's process tree still runs, free if it has
/// no probe, unknown otherwise.
fn resource_states(ctx: &Context, executor: &Executor) -> Vec<ResourceStatus> {
    let now = Timestamp::now();
    executor.check_lingering();
    let screen_locked = ctx.screen_locked();
    ctx.config
        .resources
        .iter()
        .map(|(name, def)| {
            let lingering = executor.lingering_holder_of(name);
            let holder = executor.holder_of(name);
            let locked = screen_locked && holder.is_none() && def.is_desktop(name);
            let (state, detail) = match (holder, lingering, &def.probe) {
                (_, Some(_), _) => (
                    ResourceState::Busy,
                    Some("processes of an ended attempt still run".to_owned()),
                ),
                (Some(_), None, _) => (ResourceState::Held, None),
                _ if locked => (ResourceState::Busy, Some(SCREEN_LOCKED.to_owned())),
                (None, None, None) => (ResourceState::Free, None),
                (None, None, Some(_)) => (ResourceState::Unknown, None),
            };
            ResourceStatus {
                name: name.clone(),
                locked: locked && lingering.is_none(),
                state,
                held_by: holder,
                detail,
                checked_at: now,
            }
        })
        .collect()
}

/// A heartbeat.
pub(crate) fn heartbeat(ctx: &Context, executor: &Executor) -> Heartbeat {
    Heartbeat {
        node_time: Timestamp::now(),
        boot_id: ctx.store.boot_id().clone(),
        running: executor.running(),
        resources: resource_states(ctx, executor),
        free_disk_bytes: qarig_platform::free_disk_bytes(&ctx.data_dir).ok(),
        rate_limits: ctx.rate_limits(),
        outbox: ctx.store.stats().unwrap_or_default(),
        draining: executor.is_closed(),
    }
}

/// Answers a `probe`: the listed resources (all when empty) probed now, and the runtimes
/// detected again when asked. Returns whether the runtimes changed.
pub(crate) async fn probe(
    ctx: &Context,
    executor: &Executor,
    probe: &Probe,
) -> (ProbeResult, bool) {
    let mut resources = Vec::new();
    for (name, def) in &ctx.config.resources {
        if !probe.resources.is_empty() && !probe.resources.contains(name) {
            continue;
        }
        resources.push(probe_one(executor, name, def).await);
    }
    let changed = probe.runtimes && ctx.detect_runtimes().await;
    let runtimes = if probe.runtimes {
        wire_runtimes(ctx)
    } else {
        Vec::new()
    };
    (
        ProbeResult {
            probe_id: probe.probe_id,
            resources,
            runtimes,
        },
        changed,
    )
}

async fn probe_one(
    executor: &Executor,
    name: &ResourceName,
    def: &qarig_protocol::config::ResourceDef,
) -> ResourceStatus {
    executor.check_lingering();
    if let Some(job) = executor.lingering_holder_of(name) {
        return ResourceStatus {
            name: name.clone(),
            state: ResourceState::Busy,
            held_by: Some(job),
            locked: false,
            detail: Some("processes of an ended attempt still run".to_owned()),
            checked_at: Timestamp::now(),
        };
    }
    if let Some(job) = executor.holder_of(name) {
        return ResourceStatus {
            name: name.clone(),
            state: ResourceState::Held,
            held_by: Some(job),
            locked: false,
            detail: None,
            checked_at: Timestamp::now(),
        };
    }
    let outcome = policy::probe_resource(def).await;
    let locked = def.is_desktop(name) && executor.screen_locked();
    ResourceStatus {
        name: name.clone(),
        state: if locked {
            ResourceState::Busy
        } else {
            outcome.state
        },
        held_by: None,
        locked,
        detail: outcome.detail,
        checked_at: Timestamp::now(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_hub_of_1_0_gets_no_array_entries() {
        let mut config = NodeConfig::default();
        config.policy.mcp_commands = vec![
            "uvx".into(),
            McpCommandRule::Prefix(vec!["npx".into(), "-y".into(), "some-mcp".into()]),
        ];
        let current = mcp_commands_for(&config, Some(ProtocolVersion::new(1, 1)));
        assert_eq!(current, config.policy.mcp_commands);
        let older = mcp_commands_for(&config, Some(ProtocolVersion::new(1, 0)));
        assert_eq!(older, vec![McpCommandRule::from("uvx")]);
        assert_eq!(mcp_commands_for(&config, None), older);
    }
}
