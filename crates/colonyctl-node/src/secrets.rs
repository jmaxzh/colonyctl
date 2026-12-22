//! Values of `${node:NAME}` secret references (architecture §10, ADR 0020).
//!
//! In M1a the node reads them from `secrets.toml` in its data directory, a flat TOML
//! table of names and string values:
//!
//! ```toml
//! MOBILE_TOKEN = "..."
//! ```
//!
//! The file is the owner's to write; colonyctl never writes it. It is protected by the
//! node's data directory, which is created readable only by the user, and must itself be
//! readable only by the user. The node reads it again while preparing each attempt, so
//! changes apply without a restart; a missing file means no secrets. A reference whose
//! name the file does not hold rejects the attempt
//! ([`colonyctl_runtimes::RuntimeError::MissingSecret`], `invalid_request`).
//!
//! The operating system's credential store becomes the primary source in M2; this file
//! stays as its fallback.

use std::collections::BTreeMap;
use std::fmt;
use std::io;
use std::path::Path;

use colonyctl_protocol::domain::{NODE_SECRET_PREFIX, node_secret_refs};
use colonyctl_runtimes::plan::SecretSource;

use crate::NodeError;

/// The secrets file's name in the node's data directory.
pub const SECRETS_FILE_NAME: &str = "secrets.toml";

/// Secret values read from a secrets file. `Debug` shows the names only.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct FileSecrets {
    values: BTreeMap<String, String>,
}

impl fmt::Debug for FileSecrets {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_set().entries(self.values.keys()).finish()
    }
}

impl FileSecrets {
    /// Reads the secrets file at `path`. A missing file gives no secrets. Fails when the
    /// file is not TOML, holds a value that is not a string, or a name that is not a
    /// valid secret name (letters, digits and `_`, not starting with a digit).
    pub fn load(path: &Path) -> Result<Self, NodeError> {
        let text = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(source) => {
                return Err(NodeError::Io {
                    operation: "read",
                    path: path.to_path_buf(),
                    source,
                });
            }
        };
        Self::parse(&text).map_err(|message| NodeError::Secrets {
            path: path.to_path_buf(),
            message,
        })
    }

    /// Parses the content of a secrets file; the error names the problem without
    /// repeating any value.
    pub fn parse(text: &str) -> Result<Self, String> {
        let table: toml::Table = text
            .parse()
            .map_err(|e: toml::de::Error| e.message().to_owned())?;
        let mut values = BTreeMap::new();
        for (name, value) in table {
            let reference = format!("{NODE_SECRET_PREFIX}{name}}}");
            if node_secret_refs(&reference).map(|names| names.len()) != Ok(1) {
                return Err(format!(
                    "`{name}` is not a valid secret name: use letters, digits and `_`, not starting with a digit"
                ));
            }
            let toml::Value::String(value) = value else {
                return Err(format!("the value of `{name}` must be a string"));
            };
            values.insert(name, value);
        }
        Ok(Self { values })
    }

    /// The names of the secrets, sorted.
    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.values.keys().map(String::as_str)
    }
}

impl SecretSource for FileSecrets {
    fn secret(&self, name: &str) -> Option<String> {
        self.values.get(name).cloned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_string_values_by_name() {
        let secrets =
            FileSecrets::parse("MOBILE_TOKEN = \"s3cr3t\"\n_other1 = \"x\"\n").unwrap_or_default();
        assert_eq!(secrets.secret("MOBILE_TOKEN").as_deref(), Some("s3cr3t"));
        assert_eq!(secrets.secret("missing"), None);
        assert_eq!(
            secrets.names().collect::<Vec<_>>(),
            vec!["MOBILE_TOKEN", "_other1"]
        );
        assert!(!format!("{secrets:?}").contains("s3cr3t"));
    }

    #[test]
    fn refuses_bad_names_and_values_without_echoing_them() {
        assert!(FileSecrets::parse("1A = \"x\"").is_err());
        assert!(FileSecrets::parse("\"A-B\" = \"x\"").is_err());
        let err = FileSecrets::parse("A = 42").err().unwrap_or_default();
        assert!(err.contains("`A`") && !err.contains("42"));
        assert!(FileSecrets::parse("[table]\nA = \"x\"").is_err());
        let err = FileSecrets::parse("A = \"s3cr3t").err().unwrap_or_default();
        assert!(!err.contains("s3cr3t"));
    }

    #[test]
    fn a_missing_file_has_no_secrets() {
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let secrets = FileSecrets::load(&dir.path().join(SECRETS_FILE_NAME))
            .unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(secrets.names().count(), 0);
    }
}
