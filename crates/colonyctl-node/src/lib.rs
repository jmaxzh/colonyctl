//! The colonyctl node program: dials the hub, keeps events in a local SQLite outbox
//! until the hub acknowledges them, runs jobs at most once per attempt, archives the
//! agent's raw output, and (from M1b) receives OpenTelemetry and collects transcripts.
//!
//! Status: M1a in progress. See docs/architecture.md §6 and §7.

#![warn(missing_docs)]

pub mod db;
