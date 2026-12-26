//! Runtimes that drive coding agents: Codex through `codex app-server` (M1a), Claude
//! Code through the user's own `claude` CLI in stream-json mode (M1b), and ACP agents
//! (planned). See `docs/architecture.md` §8 and ADRs 0012 and 0018.
//!
//! This crate defines the interface every runtime implements ([`Runtime`],
//! [`AgentSession`]) and the types around it:
//!
//! - [`JobSpec`] and [`JobDir`]: what an attempt is and where its files live.
//! - [`LaunchPlan`]: how to start the agent, computed before anything runs.
//! - [`SessionIo`]: where a session reports ([`EventSink`] of [`SessionEvent`]s), its
//!   [`RawArchive`] (`protocol.ndjson`), its [`ApprovalPolicy`] and the [`Redactor`].
//! - [`RuntimeInfo`], [`QuotaSnapshot`]: what [`Runtime::detect`] and
//!   [`Runtime::quota`] report.
//! - [`AgentRequest`] and [`Decision`]: approvals and questions, answered from the
//!   definition, never by waiting for a human.
//! - [`RuntimeRegistry`]: the runtimes a node offers, keyed by [`RuntimeId`];
//!   [`default_registry`] builds it from a node's configuration.
//! - [`TelemetryRecord`] and [`TelemetryMapper`]: how a runtime reads its agent's
//!   OpenTelemetry, which the node receives per attempt ([`Runtime::telemetry`]).
//! - [`FingerprintInput`] and [`SessionDetails`]: what goes into an attempt's
//!   environment fingerprint ([`Runtime::fingerprint_inputs`], [`fingerprint`]) and what a
//!   session reports about itself ([`SessionEvent::SessionInfo`]).
//! - [`CodexRuntime`] and [`CodexOptions`]: the Codex runtime (M1a).
//! - [`ClaudeCodeRuntime`] and [`ClaudeOptions`]: the Claude Code runtime (M1b); how it
//!   maps onto the interface is in the [`claude`] module.
//!
//! Every runtime does two things with the agent's output: it archives every line byte
//! for byte with the node's receive time, and it parses lines leniently into steps that
//! point back into the archive. A parse failure is recorded and never fails the job.
//!
//! # How the Codex runtime maps onto the interface
//!
//! | Step | Codex `app-server` |
//! |---|---|
//! | `capabilities` | skills, telemetry (OTLP/HTTP to the attempt's endpoint) and a structured verdict (`outputSchema`) |
//! | `detect` | find the Codex the user runs (on Windows inside the Codex app package), `--version`, login and plan from `account/read`; a warning outside the desktop session (Windows session 0) |
//! | `quota` | `account/rateLimits/read` in a short-lived app-server |
//! | `prepare` | outside the desktop session (Windows session 0), refuse `read-only` and `workspace-write` jobs ([`RuntimeError::Unavailable`]): Codex's sandboxed commands time out there; `program` = that Codex; `args` = `-c` overrides plus `app-server`: per-job `mcp_servers.<name>.*` with `default_tools_approval_mode="approve"` and `env_vars` forwarding the server's variables, `QARIG_JOB_ID` and the attempt marker (values only in the environment; URL servers get headers that hold secrets through `env_http_headers`), `shell_environment_policy.exclude` with [`LaunchPlan::mcp_env_names`] so the agent's commands do not see them, every other enabled MCP server of Codex's effective configuration (`config/read` from the job's working directory) `enabled=false` (bare TOML keys), apps, plugins, computer use and analytics off, the log and metric exporters sent as OTLP/HTTP protobuf to [`JobSpec::telemetry`] with prompts not logged (all exporters off without one); `env` = [`JobSpec::base_env`] (`QARIG_JOB_ID`, the attempt marker), `CODEX_HOME` when configured and `OTEL_RESOURCE_ATTRIBUTES` with the endpoint's resource attributes; `env_remove` = the `OTEL_*` variables of the node's environment; `mcp_env` = the MCP servers' variables, secrets still as references; `session` = `thread/start` parameters (model, `cwd`, `approvalPolicy`, `sandbox`, `developerInstructions`), `turn/start` parameters (effort, `outputSchema` when a verdict is requested), skill paths under [`JobDir::skills_dir`], the expected MCP server names |
//! | `start` | spawn a process tree, send `Spawned`, `initialize`, `skills/extraRoots/set`, `thread/start` (thread id = session id, `path` = rollout transcript), `mcpServerStatus/list` and refuse extra servers that are not switched off (`runtimeStatus` `disabled`, or `enabled = false` in `config/read`), `account/read` for the billing mode, then `SessionInfo` with the CLI version, model, billing mode, active servers and a report (every listed server with its status and tool names, the digest of the effective configuration `prepare` read, secrets masked) |
//! | `send` | `turn/start` with a text item and, on the first turn, `skill` items |
//! | server requests | approvals mapped to [`AgentRequest`]; [`Decision`] mapped to `accept`/`decline`; questions declined |
//! | `interrupt` | `turn/interrupt`; the turn ends with `turn/completed` status `interrupted` |
//! | `dispose` | close stdin and wait (the last telemetry batch is only sent on a graceful exit), then end the tree |
//! | `resume` | a new attempt (M3): `thread/resume` of the earlier attempt's thread with the new attempt's plan; never after a node restart |
//! | `collect` | the rollout file as a transcript |
//! | `transcript_usage` | the rollout's `token_usage_record` lines as `codex_rollout` usage, keyed by `response_id` ([`codex::rollout_usage`]) |
//! | `telemetry` | completed responses (`codex.sse_event`) as `otel` usage, the account id (`user.account_id`), an allow-list of attributes ([`codex::CodexTelemetry`]) |
//! | `fingerprint_inputs` | `CODEX_HOME`'s `config.toml`, `AGENTS.md` and `skills/` |

#![warn(missing_docs)]
#![forbid(unsafe_code)]

pub mod approval;
pub mod archive;
pub mod claude;
pub mod codex;
pub mod command;
mod error;
pub mod fingerprint;
pub mod info;
pub mod io;
pub mod job;
mod lines;
pub mod plan;
pub mod redact;
pub mod registry;
mod runtime;
mod stderr;
pub mod telemetry;

pub use approval::{AgentRequest, ApprovalPolicy, Decision};
pub use archive::{Direction, RawArchive, RawHeader};
pub use claude::{ClaudeCodeRuntime, ClaudeOptions};
pub use codex::{CodexOptions, CodexRuntime};
pub use command::CommandRuntime;
pub use error::RuntimeError;
pub use fingerprint::{FingerprintInput, InputFormat};
pub use info::{BillingMode, LoginState, QuotaSnapshot, RuntimeInfo};
pub use io::{
    EventSink, SessionDetails, SessionEvent, SessionExit, SessionIo, StepDraft, TurnEnd, TurnStatus,
};
pub use job::{Fork, JobDir, JobSpec, TelemetryEndpoint};
pub use plan::{EnvValue, LaunchPlan, PlannedCopy, PlannedFile, SecretSource};
pub use qarig_protocol::domain::RuntimeId;
pub use redact::Redactor;
pub use registry::{RuntimeRegistry, claude_options, codex_options, default_registry};
pub use runtime::{AgentSession, Artifact, Runtime, SessionRef, Steered, TranscriptUsage};
pub use telemetry::{TelemetryMapper, TelemetryMapping, TelemetryRecord};
