//! The colonyctl node program: dials the hub, keeps events in a local SQLite outbox
//! until the hub acknowledges them, runs jobs at most once per attempt, archives the
//! agent's raw output, and (from M1b) receives OpenTelemetry and collects transcripts.
//!
//! Status: M1a in progress. See docs/architecture.md §6 and §7.
//!
//! # Entry points
//!
//! [`Node::start`] takes [`NodeOptions`] and returns a [`NodeHandle`]. The files the node
//! keeps in its data directory are listed in [`layout`]; `${node:NAME}` secrets come from
//! [`secrets`]. See `docs/development.md`.

#![warn(missing_docs)]

pub mod db;
mod error;
pub mod layout;
mod node;
pub mod secrets;

pub use error::NodeError;
pub use node::{Node, NodeHandle, NodeOptions};
