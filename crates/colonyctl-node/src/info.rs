//! What the node tells the hub about itself: `node_info`, heartbeats and probe results
//! (`docs/protocol.md` §8.1). None of them is queued: only the latest is sent.

use colonyctl_platform::paths;
use colonyctl_protocol::Timestamp;
use colonyctl_protocol::domain::Platform;
use colonyctl_protocol::ids::ResourceName;
use colonyctl_protocol::node::{
    Heartbeat, NodeInfo, OsInfo, Probe, ProbeResult, ResourceInfo, ResourceState, ResourceStatus,
    Software,
};

use crate::context::Context;
use crate::executor::Executor;
use crate::policy;

/// The node program's name and version.
pub(crate) fn software() -> Software {
    Software {
        name: "colonyctl".to_owned(),
        version: env!("CARGO_PKG_VERSION").to_owned(),
    }
}

/// What the node offers and allows.
pub(crate) fn node_info(ctx: &Context) -> NodeInfo {
    let config = &ctx.config;
    NodeInfo {
        software: software(),
        os: OsInfo {
            platform: Platform::current(),
            name: std::env::consts::OS.to_owned(),
            version: String::new(),
            arch: std::env::consts::ARCH.to_owned(),
        },
        interactive_session: colonyctl_platform::interactive_session(),
        runtimes: ctx.detected().iter().map(|info| info.to_wire()).collect(),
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
        mcp_commands: config.policy.mcp_commands.clone(),
        mcp_urls: config.policy.mcp_urls.clone(),
        mcp_secrets: config.policy.mcp_secrets.clone(),
        workspace_roots: config
            .policy
            .workspace_roots
            .iter()
            // The hub compares these lexically with the paths dispatchers send, so they go
            // out in plain form (never Windows' internal `\\?\` form).
            .map(|root| {
                let resolved = paths::resolve(root).unwrap_or_else(|_| root.clone());
                paths::plain(&resolved).to_string_lossy().into_owned()
            })
            .collect(),
    }
}

/// The state of every declared resource as far as the node knows without probing: held
/// by an attempt, busy while an ended attempt's process tree still runs, free if it has
/// no probe, unknown otherwise.
fn resource_states(ctx: &Context, executor: &Executor) -> Vec<ResourceStatus> {
    let now = Timestamp::now();
    executor.check_lingering();
    ctx.config
        .resources
        .iter()
        .map(|(name, def)| {
            let lingering = executor.lingering_holder_of(name);
            let holder = executor.holder_of(name);
            let (state, detail) = match (holder, lingering, &def.probe) {
                (_, Some(_), _) => (
                    ResourceState::Busy,
                    Some("processes of an ended attempt still run".to_owned()),
                ),
                (Some(_), None, _) => (ResourceState::Held, None),
                (None, None, None) => (ResourceState::Free, None),
                (None, None, Some(_)) => (ResourceState::Unknown, None),
            };
            ResourceStatus {
                name: name.clone(),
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
        free_disk_bytes: colonyctl_platform::free_disk_bytes(&ctx.data_dir).ok(),
        rate_limits: ctx.rate_limits(),
        outbox: ctx.store.stats().unwrap_or_default(),
        draining: false,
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
        ctx.detected().iter().map(|info| info.to_wire()).collect()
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
    def: &colonyctl_protocol::config::ResourceDef,
) -> ResourceStatus {
    executor.check_lingering();
    if let Some(job) = executor.lingering_holder_of(name) {
        return ResourceStatus {
            name: name.clone(),
            state: ResourceState::Busy,
            held_by: Some(job),
            detail: Some("processes of an ended attempt still run".to_owned()),
            checked_at: Timestamp::now(),
        };
    }
    if let Some(job) = executor.holder_of(name) {
        return ResourceStatus {
            name: name.clone(),
            state: ResourceState::Held,
            held_by: Some(job),
            detail: None,
            checked_at: Timestamp::now(),
        };
    }
    let outcome = policy::probe_resource(def).await;
    ResourceStatus {
        name: name.clone(),
        state: outcome.state,
        held_by: None,
        detail: outcome.detail,
        checked_at: Timestamp::now(),
    }
}
