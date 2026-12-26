//! Domain types shared by the hub, the nodes, the API and the configuration files.
//!
//! See `docs/architecture.md` §2 (concepts), §4 (agent definitions) and §7 (execution
//! semantics).

mod agent;
mod check;
mod files;
mod job;
mod message;
mod model;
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
pub use files::{
    JobFile, LocalChanges, LocalCode, MAX_CHANGED_FILES, MAX_JOB_FILE_BYTES, MAX_JOB_FILES,
    MAX_REQUIRED_COMMITS, SNAPSHOT_REF,
};
pub use job::{
    Dispatcher, DispatcherKind, JobState, Outcome, Verdict, VerdictReport, WorkspaceSpec,
};
pub use message::MessageState;
pub use model::{MAX_MODEL_BYTES, ModelInfo, model_name_problem, newest_sol};
pub use runtime::{ParseRuntimeIdError, RuntimeId};
pub use secret::{NODE_SECRET_PREFIX, SecretRefError, node_secret_refs};
