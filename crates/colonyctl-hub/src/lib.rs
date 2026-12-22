//! The colonyctl hub: scheduling, leases, SQLite storage (state, events and inbound
//! progress committed in one transaction), the HTTP API and board on 127.0.0.1:7600,
//! the node protocol endpoint on 7601, and SSH tunnel upkeep.
//!
//! Status: M1a in progress. See docs/architecture.md §3, §5–§7 and §12.
//!
//! # Entry points
//!
//! [`Hub::start`] takes [`HubOptions`] and returns a [`HubHandle`]: the bound addresses,
//! board login links, node provisioning ([`HubHandle::provision_node`]) and
//! [`HubHandle::shutdown`]. The files the hub keeps in its data directory are listed in
//! [`layout`]. See `docs/development.md`.

#![warn(missing_docs)]

pub mod db;
mod error;
mod hub;
pub mod layout;

pub use error::HubError;
pub use hub::{Hub, HubHandle, HubOptions, LOCAL_NODE_NAME};
