//! colonyctl's shared types: the node protocol between hub and nodes, the HTTP API,
//! the configuration files and the domain types (tasks, jobs, attempts, agent
//! definitions, outcomes, verdicts, steps and usage).
//!
//! These types are the public contract of colonyctl. JSON Schemas generated from them
//! live in `docs/schemas/` and are described in `docs/protocol.md` and `docs/api.md`;
//! TypeScript bindings for the board live in `web/src/generated/`. This crate depends on
//! nothing else in the workspace.
//!
//! # Conventions
//!
//! - JSON field names are `camelCase` on every wire (node protocol and HTTP API); enum
//!   values and type tags are `snake_case` (`agent_error`, `job_finished`). Values that
//!   name runtimes or come from configuration keep their configuration spelling
//!   (`claude-code`, `workspace-write`).
//! - TOML configuration keys are `snake_case`.
//! - Timestamps are RFC 3339 strings in UTC ([`Timestamp`]).
//! - Enums that are certain to grow are `#[non_exhaustive]`. On the wire, new enum values
//!   and event kinds are only introduced together with a protocol minor version
//!   ([`node::PROTOCOL_VERSION`]); unknown node event kinds are preserved
//!   ([`node::NodeEvent::Unknown`]), events that cannot be read are kept as raw JSON
//!   ([`node::NodeEvent::Invalid`]), and enums of stable-core frames read values of later
//!   versions as `Unknown`.
//! - Content hashes of JSON values are computed over [`canonical_json`].
//! - Text produced by agents is untrusted. API types put it under fields named
//!   `untrusted` so orchestrators can tell it apart from facts recorded by colonyctl.
//!
//! # Modules
//!
//! - [`ids`]: identifier newtypes.
//! - [`domain`]: runtimes, agent definitions and snapshots, outcomes, verdicts, job
//!   states, workspaces, dispatcher identity.
//! - [`steps`]: the normalised records an attempt is made of.
//! - [`usage`]: per-request token usage and rate-limit snapshots.
//! - [`node`]: the node protocol (WebSocket frames, authentication, events, commands,
//!   the blob endpoint).
//! - [`api`]: the HTTP API, the board's server-sent events and the MCP tool parameters.
//! - [`config`]: `colonyctl.toml` (hub) and `node.toml` (node).
//! - [`schema`]: JSON Schema and TypeScript generation.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

pub mod api;
pub mod config;
pub mod domain;
mod hash;
pub mod ids;
pub mod node;
pub mod schema;
pub mod steps;
mod timestamp;
pub mod usage;

pub use hash::{ParseDigestError, Sha256Digest, canonical_json};
pub use timestamp::{Timestamp, TimestampError};
