//! The node program's files in its data directory (`docs/development.md`, "Data
//! directory").
//!
//! A node's data directory is the `node` subdirectory of qarig's data directory
//! ([`node_data_dir`]), on every machine: next to the hub's files on the hub's machine
//! (the built-in local node of `qarig up`), alone on other machines. So `qarig up`
//! and `qarig node run` on one machine are the same node, and its lock keeps them
//! from running at once.
//!
//! | Path | Content |
//! |---|---|
//! | `node.toml` | the node configuration ([`NODE_CONFIG_FILE_NAME`]) |
//! | `node.db` | identity, outbox, launch records ([`DB_FILE_NAME`], `docs/data-model.md` §6) |
//! | `node.lock` | the lock that keeps a second node program off the directory ([`NODE_LOCK_FILE_NAME`]) |
//! | `node-token` | the node token, user-only ([`NODE_TOKEN_FILE_NAME`]); `[node] token_file` may point elsewhere |
//! | `secrets.toml` | values of `${node:NAME}` secret references, user-only ([`SECRETS_FILE_NAME`], [`crate::secrets`]) |
//! | `bundles/<sha256>.tar` | verified skill bundles fetched from the hub, kept while a job directory lists them |
//! | `incoming/` | code sent along with jobs, while their worktrees are made |
//! | `jobs/<job>-<attempt>-<epoch>/` | attempt directories ([`qarig_runtimes::JobDir`]); `bundles.txt` in each lists the bundles its attempt used |
//! | `worktrees/` | git worktrees for jobs, unless `[node] worktree_root` names another place |

use std::path::{Path, PathBuf};

pub use qarig_platform::lock::NODE_LOCK_FILE_NAME;
pub use qarig_protocol::config::NODE_CONFIG_FILE_NAME;

pub use crate::db::DB_FILE_NAME;
pub use crate::secrets::SECRETS_FILE_NAME;

/// The subdirectory of qarig's data directory that is the node's data directory.
pub const NODE_DIR_NAME: &str = "node";

/// The default place of jobs' git worktrees in the node's data directory (`[node]
/// worktree_root`).
pub const WORKTREES_DIR_NAME: &str = "worktrees";

/// The node token's default file name in the node's data directory.
pub const NODE_TOKEN_FILE_NAME: &str = "node-token";

/// The node's data directory for qarig's data directory `qarig_data_dir`
/// (`QARIG_HOME` or the platform default): `<qarig_data_dir>/node`.
pub fn node_data_dir(qarig_data_dir: &Path) -> PathBuf {
    qarig_data_dir.join(NODE_DIR_NAME)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_node_lives_below_the_data_dir() {
        assert_eq!(
            node_data_dir(Path::new("home")),
            Path::new("home").join("node")
        );
    }
}
