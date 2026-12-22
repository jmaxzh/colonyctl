//! The colonyctl hub: scheduling, leases, SQLite storage (state, events and inbound
//! progress committed in one transaction), the HTTP API and board on 127.0.0.1:7600,
//! the node protocol endpoint on 7601, and SSH tunnel upkeep.
//!
//! Status: M1a in progress. See docs/architecture.md §3, §5–§7 and §12.

#![warn(missing_docs)]

pub mod db;
