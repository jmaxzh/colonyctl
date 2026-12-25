//! The qarig hub: scheduling, leases, SQLite storage (state, events and inbound
//! progress committed in one transaction), the HTTP API and board on 127.0.0.1:7600,
//! the node protocol endpoint on 7601, and the SSH tunnels to the nodes.
//!
//! See docs/architecture.md §3, §5–§7 and §12, docs/protocol.md, docs/api.md and
//! docs/data-model.md.
//!
//! # Entry points
//!
//! [`Hub::start`] takes [`HubOptions`] and returns a [`HubHandle`]: the bound addresses,
//! board login links, node provisioning ([`HubHandle::provision_node`]) and
//! [`HubHandle::shutdown`]. The files the hub keeps in its data directory are listed in
//! [`layout`]. See `docs/development.md`.

#![warn(missing_docs)]

mod agents;
mod api;
mod blobs;
mod core;
pub mod db;
mod error;
mod files;
mod hub;
mod jobs;
mod keys;
pub mod layout;
mod messages;
mod node;
mod nodes;
pub mod pack;
mod quota;
mod reports;
mod sched;
mod startup;
mod store;
mod tunnel;
mod usage;
mod util;
mod views;

pub use error::HubError;
pub use hub::{Hub, HubHandle, HubOptions, LOCAL_NODE_NAME};
pub use tunnel::{end_left_behind as end_left_behind_tunnels, other_forwards};
