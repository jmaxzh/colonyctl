//! The qarig node program: dials the hub, keeps events in a local SQLite outbox
//! until the hub acknowledges them, runs jobs at most once per attempt, archives the
//! agent's raw output, receives the agents' OpenTelemetry on one endpoint per attempt,
//! and collects transcripts.
//!
//! Status: M1a, with M1b's telemetry receiver. See docs/architecture.md §6, §7 and §9.1
//! and docs/protocol.md.
//!
//! # Entry points
//!
//! [`Node::start`] takes [`NodeOptions`] and returns a [`NodeHandle`]. The files the node
//! keeps in its data directory are listed in [`layout`]; `${node:NAME}` secrets come from
//! [`secrets`]. See `docs/development.md`.

#![warn(missing_docs)]

mod blob;
mod bundle;
mod cleanup;
mod connection;
mod context;
pub mod db;
mod error;
mod executor;
mod files;
mod fprint;
mod info;
pub mod inspect;
pub mod layout;
mod node;
mod otlp;
mod policy;
mod quota;
mod report;
mod repos;
pub mod secrets;
mod store;
#[cfg(test)]
mod testgit;
mod worktree;
mod writer;

pub use cleanup::{KeptWorktree, kept_worktrees};
pub use error::NodeError;
pub use node::{Node, NodeHandle, NodeOptions, ScreenLock};
pub use repos::check_git;
