//! Configuration files: `colonyctl.toml` on the hub ([`HubConfig`]) and `node.toml` on
//! each node ([`NodeConfig`]) (ADR 0010).
//!
//! Every table refuses unknown keys: a misspelt key (for example `permision`) would
//! otherwise silently fall back to a default.

mod hub;
mod node;

pub use hub::{HubConfig, HubSettings, NodeEntry};
pub use node::{
    ClaudeCodeSettings, CodexSettings, McpCommandRule, McpRefusal, NodeConfig, NodePolicy,
    NodeSection, RepoDef, ResourceDef, RuntimeSettings, mcp_url_allowed,
};

use crate::domain::DefinitionError;

/// The hub configuration's file name.
pub const HUB_CONFIG_FILE_NAME: &str = "colonyctl.toml";

/// The node configuration's file name.
pub const NODE_CONFIG_FILE_NAME: &str = "node.toml";

/// The environment variable that overrides the data directory.
pub const HOME_ENV_VAR: &str = "COLONYCTL_HOME";

/// Errors in configuration files.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum ConfigError {
    /// Not valid TOML, or a key or value of the wrong type, or an unknown key.
    #[error("{0}")]
    Toml(#[from] toml::de::Error),
    /// An invalid agent or MCP server definition.
    #[error("{0}")]
    Definition(#[from] DefinitionError),
    /// Another invalid value.
    #[error("{0}")]
    Invalid(String),
}
