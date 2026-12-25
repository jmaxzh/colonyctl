//! The hub's files in its data directory (`docs/development.md`, "Data directory").
//!
//! The hub's data directory is qarig's data directory itself: `QARIG_HOME`, or
//! the platform default ([`qarig_platform::data_dir`]). It is created readable only
//! by the user.
//!
//! | Path | Content |
//! |---|---|
//! | `qarig.toml` | the hub configuration ([`HUB_CONFIG_FILE_NAME`]); relative paths in it (agent instructions) are relative to the data directory |
//! | `qarig.db` | the database, a public contract ([`DB_FILE_NAME`], `docs/data-model.md`) |
//! | `hub.lock` | the lock that keeps a second hub off the directory ([`HUB_LOCK_FILE_NAME`]) |
//! | `api-token` | the API token, user-only ([`API_TOKEN_FILE_NAME`]) |
//! | `secrets/node-keys` | the derived node keys `K`, user-only ([`NODE_KEYS_FILE`]) |
//! | `secrets/account-hmac-key` | the key of account HMACs, user-only ([`ACCOUNT_HMAC_KEY_FILE`]) |
//! | `blobs/` | content-addressed blobs and partial uploads ([`BLOBS_DIR_NAME`]); its inner layout is the hub's own |
//! | `tunnels.json` | the `ssh` processes of the tunnels, while they run ([`TUNNELS_FILE_NAME`]) |
//! | `node/` | the data directory of the machine's node program, also of the built-in local node of `qarig up` (`qarig_node::layout`); the hub never writes into it |

pub use qarig_platform::lock::HUB_LOCK_FILE_NAME;
pub use qarig_protocol::api::API_TOKEN_FILE_NAME;
pub use qarig_protocol::config::HUB_CONFIG_FILE_NAME;

pub use crate::db::DB_FILE_NAME;

/// The user-only directory holding the hub's key files.
pub const SECRETS_DIR_NAME: &str = "secrets";

/// The derived node keys, relative to the data directory (protocol §3).
pub const NODE_KEYS_FILE: &str = "secrets/node-keys";

/// The key of account HMACs, relative to the data directory (data model §1).
pub const ACCOUNT_HMAC_KEY_FILE: &str = "secrets/account-hmac-key";

/// The directory of content-addressed blobs (protocol §9).
pub const BLOBS_DIR_NAME: &str = "blobs";

/// The `ssh` processes of the tunnels, to end those a killed hub left behind.
pub const TUNNELS_FILE_NAME: &str = "tunnels.json";
