//! colonyctl's data directory and the configuration files in it, as the binary reads them
//! (`docs/development.md` §3, §4; ADR 0020).
//!
//! The data directory is `COLONYCTL_HOME` or the platform default. The hub's
//! configuration is `colonyctl.toml` in it, the node's `node/node.toml`; a missing file
//! means the defaults. `[hub] data_dir` and `[node] data_dir` sit in files that are
//! themselves found in the data directory, so the binary cannot follow them; it warns when
//! they name another directory (ADR 0020).

use std::path::{Path, PathBuf};

use anyhow::Context;
use colonyctl_node::layout::{NODE_TOKEN_FILE_NAME, node_data_dir};
use colonyctl_protocol::api::API_TOKEN_FILE_NAME;
use colonyctl_protocol::config::{
    HUB_CONFIG_FILE_NAME, HubConfig, NODE_CONFIG_FILE_NAME, NodeConfig,
};
use url::Url;

use crate::client::ApiClient;
use crate::failure::Failure;

/// colonyctl's data directory and where its path came from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Home {
    /// The directory (the hub's data directory).
    pub dir: PathBuf,
    /// Whether `COLONYCTL_HOME` chose it.
    pub from_env: bool,
}

impl Home {
    /// The data directory: `COLONYCTL_HOME`, else the platform default. Not created.
    pub fn locate() -> anyhow::Result<Self> {
        let from_env = std::env::var_os(colonyctl_platform::HOME_ENV_VAR)
            .is_some_and(|value| !value.is_empty());
        let dir = colonyctl_platform::data_dir().context("cannot find the data directory")?;
        Ok(Self { dir, from_env })
    }

    /// `colonyctl.toml`.
    pub fn hub_config_path(&self) -> PathBuf {
        self.dir.join(HUB_CONFIG_FILE_NAME)
    }

    /// The node's data directory, `node/`.
    pub fn node_dir(&self) -> PathBuf {
        node_data_dir(&self.dir)
    }

    /// `node/node.toml`.
    pub fn node_config_path(&self) -> PathBuf {
        self.node_dir().join(NODE_CONFIG_FILE_NAME)
    }

    /// `api-token`.
    pub fn api_token_path(&self) -> PathBuf {
        self.dir.join(API_TOKEN_FILE_NAME)
    }

    /// The node token file: `[node] token_file` (relative paths are relative to the node's
    /// data directory), else `node/node-token`.
    pub fn node_token_path(&self, config: &NodeConfig) -> PathBuf {
        match &config.node.token_file {
            Some(path) => self.node_dir().join(path),
            None => self.node_dir().join(NODE_TOKEN_FILE_NAME),
        }
    }

    /// Reads `colonyctl.toml`; `None` when the file does not exist.
    pub fn read_hub_config(&self) -> anyhow::Result<Option<HubConfig>> {
        let path = self.hub_config_path();
        let Some(text) = read_optional(&path)? else {
            return Ok(None);
        };
        let config = HubConfig::from_toml_str(&text)
            .with_context(|| format!("invalid {}", path.display()))?;
        if let Some(dir) = &config.hub.data_dir {
            warn_redirect("[hub] data_dir", dir, &self.dir, &path);
        }
        Ok(Some(config))
    }

    /// Reads `colonyctl.toml`, or the defaults when it does not exist.
    pub fn hub_config(&self) -> anyhow::Result<HubConfig> {
        Ok(self.read_hub_config()?.unwrap_or_default())
    }

    /// Reads `node/node.toml`; `None` when the file does not exist.
    pub fn read_node_config(&self) -> anyhow::Result<Option<NodeConfig>> {
        let path = self.node_config_path();
        let Some(text) = read_optional(&path)? else {
            return Ok(None);
        };
        let config = NodeConfig::from_toml_str(&text)
            .with_context(|| format!("invalid {}", path.display()))?;
        if let Some(dir) = &config.node.data_dir {
            warn_redirect("[node] data_dir", dir, &self.node_dir(), &path);
        }
        Ok(Some(config))
    }

    /// The API's base URL from `[hub] api_port`.
    pub fn api_url(&self, config: &HubConfig) -> anyhow::Result<Url> {
        let text = format!("http://127.0.0.1:{}", config.hub.api_port);
        Url::parse(&text).with_context(|| format!("invalid API address {text}"))
    }

    /// A client of the hub's API: the port from `colonyctl.toml`, the token from
    /// `api-token`. A missing token means the hub never ran here (`hub_unreachable`).
    pub fn api_client(&self) -> Result<ApiClient, Failure> {
        let config = self.hub_config()?;
        let base = self.api_url(&config)?;
        let path = self.api_token_path();
        let token = match std::fs::read_to_string(&path) {
            Ok(text) => text.trim().to_owned(),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Err(Failure::unreachable(format!(
                    "no API token at {}: start the hub with `colonyctl up` (or set COLONYCTL_HOME)",
                    path.display()
                )));
            }
            Err(e) => {
                return Err(Failure::internal(format!(
                    "cannot read {}: {e}",
                    path.display()
                )));
            }
        };
        ApiClient::new(base, token)
    }
}

/// Reads a file that may be missing.
pub fn read_optional(path: &Path) -> anyhow::Result<Option<String>> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("cannot read {}", path.display())),
    }
}

fn warn_redirect(key: &str, value: &Path, used: &Path, file: &Path) {
    let same = std::path::absolute(value)
        .map(|value| value == used)
        .unwrap_or(false);
    if !same {
        tracing::warn!(
            "{key} = {} in {} is ignored: the file is read from the data directory {}; \
             set COLONYCTL_HOME to use another directory",
            value.display(),
            file.display(),
            used.display()
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_files_mean_defaults_and_bad_ones_fail() {
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let home = Home {
            dir: dir.path().to_path_buf(),
            from_env: true,
        };
        assert!(matches!(home.read_hub_config(), Ok(None)));
        assert!(matches!(home.read_node_config(), Ok(None)));
        assert_eq!(home.hub_config().map(|c| c.hub.api_port).ok(), Some(7600));
        std::fs::write(
            home.hub_config_path(),
            "[hub]\napi_port = 7700\nnode_port = 7701\n",
        )
        .unwrap_or_else(|e| panic!("{e}"));
        let config = home.hub_config().unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(
            home.api_url(&config).map(|u| u.to_string()).ok(),
            Some("http://127.0.0.1:7700/".to_owned())
        );
        std::fs::write(home.hub_config_path(), "[hub]\napi_prot = 1\n")
            .unwrap_or_else(|e| panic!("{e}"));
        assert!(home.hub_config().is_err());

        // No token: the hub never ran here.
        std::fs::write(home.hub_config_path(), "").unwrap_or_else(|e| panic!("{e}"));
        let failure = home.api_client().err().unwrap_or_else(|| panic!());
        assert_eq!(failure.code(), "hub_unreachable");
        assert_eq!(failure.exit_code(), 8);
    }

    #[test]
    fn node_token_path() {
        let home = Home {
            dir: PathBuf::from("home"),
            from_env: true,
        };
        let mut config = NodeConfig::default();
        assert_eq!(
            home.node_token_path(&config),
            Path::new("home").join("node").join("node-token")
        );
        config.node.token_file = Some(PathBuf::from("other-token"));
        assert_eq!(
            home.node_token_path(&config),
            Path::new("home").join("node").join("other-token")
        );
    }
}
