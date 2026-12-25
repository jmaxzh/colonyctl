//! Domain types shared by the hub, the nodes, the API and the configuration files.
//!
//! See `docs/architecture.md` §2 (concepts), §4 (agent definitions) and §7 (execution
//! semantics).

mod agent;
mod check;
mod job;
mod message;
mod runtime;
mod secret;

pub use agent::{
    AGENT_DEF_HASH_DOMAIN, AgentDef, AgentDefSnapshot, DefinitionError, Effort, McpServerDef,
    Permissions, Platform, RequirementConflict, Requirements, ResolvedAgentDef, SkillRef,
    SnapshotMcpServer, SnapshotRequirements, VerdictMode,
};
pub use check::{
    Baseline, CheckOutcome, CheckSpec, CheckStatus, MAX_CHECK_TITLE_BYTES, MAX_CHECKS, verdict_of,
    verdict_report_of,
};
pub use job::{
    Dispatcher, DispatcherKind, JobState, Outcome, Verdict, VerdictReport, WorkspaceSpec,
};
pub use message::MessageState;
pub use runtime::{ParseRuntimeIdError, RuntimeId};
pub use secret::{NODE_SECRET_PREFIX, SecretRefError, node_secret_refs};
