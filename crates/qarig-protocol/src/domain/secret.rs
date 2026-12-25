/// The prefix of a node secret reference: `${node:NAME}`.
///
/// Secret references may appear in MCP server `env` and `headers` values. The hub stores
/// and forwards them verbatim; only the node resolves them, from a file only its
/// user can read (`secrets.toml`), and passes them on through environment variables only: to a stdio
/// server in its environment, to a URL server's headers through an environment variable
/// the agent CLI reads (Codex `bearer_token_env_var` / `env_http_headers`). Values never
/// appear on a command line or in a file. Known secret values are replaced before data
/// leaves the node.
pub const NODE_SECRET_PREFIX: &str = "${node:";

/// A malformed `${node:NAME}` reference.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SecretRefError {
    /// `${node:` without a closing `}`.
    #[error("unterminated secret reference at byte {0}")]
    Unterminated(usize),
    /// The name is empty or contains characters other than `A-Z`, `a-z`, `0-9` and `_`,
    /// or starts with a digit.
    #[error("invalid secret name `{0}`: use letters, digits and `_`, not starting with a digit")]
    InvalidName(String),
}

/// Returns the names of all `${node:NAME}` references in `value`, in order.
///
/// Text outside references is not interpreted; there is no escape syntax.
pub fn node_secret_refs(value: &str) -> Result<Vec<&str>, SecretRefError> {
    let mut names = Vec::new();
    let mut rest = value;
    let mut offset = 0;
    while let Some(start) = rest.find(NODE_SECRET_PREFIX) {
        let after = &rest[start + NODE_SECRET_PREFIX.len()..];
        let Some(end) = after.find('}') else {
            return Err(SecretRefError::Unterminated(offset + start));
        };
        let name = &after[..end];
        if !is_valid_secret_name(name) {
            return Err(SecretRefError::InvalidName(name.to_owned()));
        }
        names.push(name);
        let consumed = start + NODE_SECRET_PREFIX.len() + end + 1;
        offset += consumed;
        rest = &rest[consumed..];
    }
    Ok(names)
}

fn is_valid_secret_name(name: &str) -> bool {
    let mut chars = name.chars();
    matches!(chars.next(), Some(c) if c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_references() {
        assert_eq!(
            node_secret_refs("Bearer ${node:API_TOKEN} and ${node:other_1}"),
            Ok(vec!["API_TOKEN", "other_1"])
        );
        assert_eq!(node_secret_refs("plain"), Ok(vec![]));
        assert_eq!(
            node_secret_refs("${node:A"),
            Err(SecretRefError::Unterminated(0))
        );
        assert_eq!(
            node_secret_refs("${node:1A}"),
            Err(SecretRefError::InvalidName("1A".to_owned()))
        );
    }
}
