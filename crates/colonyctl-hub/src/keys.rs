//! The hub's secrets, kept in user-only files outside the database (data model §1): the
//! API token, the account HMAC key and the derived node keys.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use colonyctl_platform::write_private_file;
use colonyctl_protocol::node::auth::{AccountHmacKey, NodeAuthKey};

use crate::HubError;
use crate::util::random_hex32;

/// Reads a 64-hex-character secret from `path`, or creates it (user-only) if the file is
/// missing. Existing secrets are kept, so clients keep working across restarts.
pub(crate) fn load_or_create_hex32(path: &Path) -> Result<String, HubError> {
    match std::fs::read_to_string(path) {
        Ok(text) => {
            let value = text.trim().to_owned();
            if value.len() == 64 && value.bytes().all(|b| b.is_ascii_hexdigit()) {
                Ok(value.to_ascii_lowercase())
            } else {
                Err(HubError::InvalidOptions(format!(
                    "{} does not hold 64 hexadecimal characters; delete it to create a new one",
                    path.display()
                )))
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let value = random_hex32();
            write_private_file(path, format!("{value}\n").as_bytes())?;
            Ok(value)
        }
        Err(source) => Err(HubError::Io {
            operation: "read",
            path: path.to_path_buf(),
            source,
        }),
    }
}

/// Reads the account HMAC key, creating it if missing.
pub(crate) fn load_account_hmac_key(path: &Path) -> Result<AccountHmacKey, HubError> {
    let hex = load_or_create_hex32(path)?;
    hex.parse()
        .map_err(|_| HubError::InvalidOptions(format!("{} is not a valid key", path.display())))
}

/// The derived node keys `K` by token id, mirrored in `secrets/node-keys` (one
/// `<token id> <key hex>` line per active token).
#[derive(Debug)]
pub(crate) struct NodeKeys {
    path: PathBuf,
    keys: Mutex<BTreeMap<String, NodeAuthKey>>,
}

impl NodeKeys {
    /// Loads the file, creating an empty one if it is missing. Malformed lines are
    /// skipped (their tokens no longer authenticate; provisioning replaces them).
    pub(crate) fn load(path: &Path) -> Result<Self, HubError> {
        let mut keys = BTreeMap::new();
        match std::fs::read_to_string(path) {
            Ok(text) => {
                for line in text.lines() {
                    let mut parts = line.split_whitespace();
                    if let (Some(id), Some(key), None) = (parts.next(), parts.next(), parts.next())
                        && let Ok(key) = key.parse::<NodeAuthKey>()
                    {
                        keys.insert(id.to_owned(), key);
                    } else if !line.trim().is_empty() {
                        tracing::warn!(path = %path.display(), "skipping a malformed node key line");
                    }
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                write_private_file(path, b"")?;
            }
            Err(source) => {
                return Err(HubError::Io {
                    operation: "read",
                    path: path.to_path_buf(),
                    source,
                });
            }
        }
        Ok(Self {
            path: path.to_path_buf(),
            keys: Mutex::new(keys),
        })
    }

    /// The key of a token id.
    pub(crate) fn get(&self, token_id: &str) -> Option<NodeAuthKey> {
        self.keys
            .lock()
            .ok()
            .and_then(|keys| keys.get(token_id).copied())
    }

    /// Removes `revoked` token ids, adds `(token_id, key)` if given and rewrites the file.
    pub(crate) fn replace(
        &self,
        revoked: &[String],
        added: Option<(&str, NodeAuthKey)>,
    ) -> Result<(), HubError> {
        let mut keys = self
            .keys
            .lock()
            .map_err(|_| HubError::InvalidOptions("node key table poisoned".to_owned()))?;
        for id in revoked {
            keys.remove(id);
        }
        if let Some((token_id, key)) = added {
            keys.insert(token_id.to_owned(), key);
        }
        let mut text = String::new();
        for (id, key) in keys.iter() {
            text.push_str(id);
            text.push(' ');
            text.push_str(&key.to_hex());
            text.push('\n');
        }
        write_private_file(&self.path, text.as_bytes())?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use colonyctl_protocol::node::auth::NodeToken;

    use super::*;

    #[test]
    fn secrets_are_created_once_and_kept() {
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let path = dir.path().join("api-token");
        let first = load_or_create_hex32(&path).unwrap_or_else(|e| panic!("{e}"));
        let second = load_or_create_hex32(&path).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(first, second);
        assert_eq!(first.len(), 64);
    }

    #[test]
    fn node_keys_survive_a_reload() {
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let path = dir.path().join("secrets").join("node-keys");
        let keys = NodeKeys::load(&path).unwrap_or_else(|e| panic!("{e}"));
        let old = NodeToken::generate();
        let new = NodeToken::generate();
        keys.replace(&[], Some((old.id().as_str(), old.auth_key())))
            .unwrap_or_else(|e| panic!("{e}"));
        keys.replace(
            &[old.id().as_str().to_owned()],
            Some((new.id().as_str(), new.auth_key())),
        )
        .unwrap_or_else(|e| panic!("{e}"));
        let reloaded = NodeKeys::load(&path).unwrap_or_else(|e| panic!("{e}"));
        assert!(reloaded.get(old.id().as_str()).is_none());
        assert_eq!(reloaded.get(new.id().as_str()), Some(new.auth_key()));
        reloaded
            .replace(&[new.id().as_str().to_owned()], None)
            .unwrap_or_else(|e| panic!("{e}"));
        assert!(reloaded.get(new.id().as_str()).is_none());
    }
}
