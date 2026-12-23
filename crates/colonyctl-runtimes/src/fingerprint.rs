//! What goes into an attempt's environment fingerprint (architecture §9.6, ADR 0023).
//!
//! The node fingerprints the environment an attempt ran in, so that runs can be compared:
//! common parts it finds itself (colonyctl and CLI versions, the operating system, the
//! workspace's git state), the files and directories the runtime names
//! ([`crate::Runtime::fingerprint_inputs`]) and the report the agent gives of what it
//! loaded ([`crate::io::SessionDetails::report`]). Only hashes, sizes, labels and names
//! leave the node, never file contents, and secrets are masked before anything is hashed
//! ([`mask_secrets`]), so that changing a secret does not change the fingerprint and no
//! hash computed from a secret leaves the node.
//!
//! This module holds what does not touch the file system: the inputs' description, the
//! masking and the content digests. The node reads the files.

use std::path::{Path, PathBuf};

use colonyctl_protocol::{Sha256Digest, canonical_json};
use serde_json::Value;

use crate::redact::Redactor;

/// What a masked value is replaced with.
pub const MASKED: &str = "<masked>";

/// Keys whose values are masked whatever their name says otherwise (compared without
/// case): environment variables and HTTP headers.
pub const MASKED_KEYS: [&str; 3] = ["env", "headers", "http_headers"];

/// Parts of key names whose values are masked (compared without case).
pub const MASKED_KEY_PARTS: [&str; 4] = ["token", "key", "secret", "password"];

/// File names never read for a fingerprint, also inside an input directory (compared
/// without case): credential files and environment files.
pub const SKIPPED_FILE_NAMES: [&str; 3] = ["auth.json", ".credentials.json", "credentials.json"];

/// A file or directory whose content goes into the environment fingerprint, named by a
/// label that does not contain the user's path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FingerprintInput {
    /// The name the fingerprint shows instead of the path, for example
    /// `codex-home/config.toml` or `workspace/.claude/settings.json`.
    pub label: String,
    /// Where it is on the node. A directory is hashed as its files' relative names
    /// (with `/`) and content digests, each file masked by its extension
    /// ([`InputFormat::for_file_name`]).
    pub path: PathBuf,
    /// How a file is read before it is hashed.
    pub format: InputFormat,
}

impl FingerprintInput {
    /// An input labelled `label` at `path`, read as `format`.
    pub fn new(label: impl Into<String>, path: impl Into<PathBuf>, format: InputFormat) -> Self {
        Self {
            label: label.into(),
            path: path.into(),
            format,
        }
    }
}

/// How an input file is read before it is hashed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum InputFormat {
    /// TOML: parsed, secrets masked ([`mask_secrets`]), hashed as canonical JSON.
    Toml,
    /// JSON: parsed, secrets masked ([`mask_secrets`]), hashed as canonical JSON.
    Json,
    /// Text without structure (instructions, skills): known secret values masked, then
    /// hashed byte for byte.
    Plain,
    /// Codex's `config.toml`: read as [`InputFormat::Toml`], without its top-level
    /// `projects` table. That table lists every folder the user trusts and changes whenever
    /// they trust another one; what it means for the job (which project layers load) is in
    /// the effective configuration of the session's report.
    CodexConfig,
}

impl InputFormat {
    /// The format of a file inside an input directory, by its extension: `.toml` and
    /// `.json` files are structured, everything else plain.
    pub fn for_file_name(name: &str) -> Self {
        let lower = name.to_ascii_lowercase();
        if lower.ends_with(".toml") {
            Self::Toml
        } else if lower.ends_with(".json") {
            Self::Json
        } else {
            Self::Plain
        }
    }
}

/// Whether a file of this name is never read for a fingerprint: a credential file
/// ([`SKIPPED_FILE_NAMES`]) or an environment file (`.env`, `.env.local`, ...).
pub fn is_skipped_file(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    SKIPPED_FILE_NAMES.contains(&lower.as_str()) || lower == ".env" || lower.starts_with(".env.")
}

/// Whether the values under `key` are masked: keys named `env`, `headers` or
/// `http_headers`, and keys that contain `token`, `key`, `secret` or `password`, without
/// regard to case.
pub fn is_secret_key(key: &str) -> bool {
    let lower = key.to_ascii_lowercase();
    MASKED_KEYS.contains(&lower.as_str())
        || MASKED_KEY_PARTS.iter().any(|part| lower.contains(part))
}

/// Replaces every value under a secret key ([`is_secret_key`]) with [`MASKED`]. Objects
/// under such a key keep their keys (so that adding a variable still shows) and lose
/// every value; arrays keep their length.
pub fn mask_secrets(value: &mut Value) {
    match value {
        Value::Object(members) => {
            for (key, member) in members.iter_mut() {
                if is_secret_key(key) {
                    mask_all(member);
                } else {
                    mask_secrets(member);
                }
            }
        }
        Value::Array(items) => items.iter_mut().for_each(mask_secrets),
        _ => {}
    }
}

fn mask_all(value: &mut Value) {
    match value {
        Value::Object(members) => members.values_mut().for_each(mask_all),
        Value::Array(items) => items.iter_mut().for_each(mask_all),
        other => *other = Value::String(MASKED.to_owned()),
    }
}

/// The digest of a JSON value as the fingerprint takes it: secrets masked
/// ([`mask_secrets`]), known secret values masked ([`Redactor::redact_json`]), then
/// SHA-256 of its canonical JSON (protocol §1.1).
pub fn json_digest(value: &Value, redactor: &Redactor) -> Sha256Digest {
    let mut value = value.clone();
    mask_secrets(&mut value);
    redactor.redact_json(&mut value);
    Sha256Digest::of(canonical_json(&value))
}

/// The digest of a file's content read as `format`: [`json_digest`] of a TOML or JSON
/// document, or SHA-256 of plain text with known secret values masked. `None` when a TOML
/// or JSON file cannot be parsed: hashing its bytes could hash a secret, so the
/// fingerprint records only that it is unreadable.
pub fn content_digest(
    format: InputFormat,
    content: &[u8],
    redactor: &Redactor,
) -> Option<Sha256Digest> {
    match format {
        InputFormat::Plain => Some(Sha256Digest::of(redactor.redact(content))),
        InputFormat::Json => serde_json::from_slice::<Value>(content)
            .ok()
            .map(|value| json_digest(&value, redactor)),
        InputFormat::Toml | InputFormat::CodexConfig => std::str::from_utf8(content)
            .ok()
            .and_then(|text| text.parse::<toml::Table>().ok())
            .map(|mut table| {
                if format == InputFormat::CodexConfig {
                    table.remove("projects");
                }
                table
            })
            .and_then(|table| serde_json::to_value(table).ok())
            .map(|value| json_digest(&value, redactor)),
    }
}

/// The environment variable that moves Claude Code's configuration directory.
pub const CLAUDE_CONFIG_DIR_ENV_VAR: &str = "CLAUDE_CONFIG_DIR";

/// Claude Code's configuration directory when nothing configures it:
/// `CLAUDE_CONFIG_DIR`, or `~/.claude`.
pub fn claude_code_config_dir() -> Option<PathBuf> {
    std::env::var_os(CLAUDE_CONFIG_DIR_ENV_VAR)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::home_dir()
                .filter(|home| home.is_absolute())
                .map(|home| home.join(".claude"))
        })
}

/// The system directory of Claude Code's managed settings files on this platform
/// (`managed-settings.json`, `managed-settings.d/`, `managed-mcp.json`), as Claude Code's
/// managed settings documentation names it.
pub fn claude_code_managed_dir() -> Option<PathBuf> {
    if cfg!(windows) {
        Some(PathBuf::from(r"C:\Program Files\ClaudeCode"))
    } else if cfg!(target_os = "macos") {
        Some(PathBuf::from("/Library/Application Support/ClaudeCode"))
    } else if cfg!(unix) {
        Some(PathBuf::from("/etc/claude-code"))
    } else {
        None
    }
}

/// What a Claude Code attempt's fingerprint hashes (plan §3.7): the configuration
/// directory's `settings.json`, `CLAUDE.md`, `rules/`, `skills/` and `agents/`; the
/// managed settings in `managed_dir`; the working directory's `.claude/settings.json`,
/// `.claude/settings.local.json`, `CLAUDE.md` and `.mcp.json` (recorded although a job
/// does not load it). Never `.credentials.json` or `~/.claude.json`, which holds the
/// account. The Claude Code runtime returns this from
/// [`crate::Runtime::fingerprint_inputs`], with [`claude_code_config_dir`] and
/// [`claude_code_managed_dir`] unless it is configured otherwise.
pub fn claude_code_inputs(
    config_dir: &Path,
    managed_dir: Option<&Path>,
    working_dir: &Path,
) -> Vec<FingerprintInput> {
    let config = |name: &str, format| {
        FingerprintInput::new(
            format!("claude-config/{name}"),
            config_dir.join(name),
            format,
        )
    };
    let mut inputs = vec![
        config("settings.json", InputFormat::Json),
        config("CLAUDE.md", InputFormat::Plain),
        config("rules", InputFormat::Plain),
        config("skills", InputFormat::Plain),
        config("agents", InputFormat::Plain),
    ];
    if let Some(managed) = managed_dir {
        let input = |name: &str, format| {
            FingerprintInput::new(format!("managed/{name}"), managed.join(name), format)
        };
        inputs.push(input("managed-settings.json", InputFormat::Json));
        inputs.push(input("managed-settings.d", InputFormat::Json));
        inputs.push(input("managed-mcp.json", InputFormat::Json));
    }
    let workspace = |name: &str, format| {
        let path = name
            .split('/')
            .fold(working_dir.to_path_buf(), |p, c| p.join(c));
        FingerprintInput::new(format!("workspace/{name}"), path, format)
    };
    inputs.push(workspace(".claude/settings.json", InputFormat::Json));
    inputs.push(workspace(".claude/settings.local.json", InputFormat::Json));
    inputs.push(workspace("CLAUDE.md", InputFormat::Plain));
    inputs.push(workspace(".mcp.json", InputFormat::Json));
    inputs
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn secrets_are_masked_by_key() {
        let mut value = json!({
            "model": "gpt-test",
            "mcp_servers": {
                "mobile": {
                    "command": "mobile-mcp",
                    "env": { "MOBILE_TOKEN": "tok-1", "MODE": "fast" },
                    "http_headers": { "Authorization": "Bearer x" },
                    "bearer_token_env_var": "MOBILE_TOKEN",
                    "args": ["--port", "1"]
                }
            },
            "apiKeyHelper": "/bin/key",
            "Headers": ["a", {"b": 1}],
            "list": [{ "client_secret": { "value": "s", "n": 2 } }]
        });
        mask_secrets(&mut value);
        assert_eq!(
            value,
            json!({
                "model": "gpt-test",
                "mcp_servers": {
                    "mobile": {
                        "command": "mobile-mcp",
                        "env": { "MOBILE_TOKEN": MASKED, "MODE": MASKED },
                        "http_headers": { "Authorization": MASKED },
                        "bearer_token_env_var": MASKED,
                        "args": ["--port", "1"]
                    }
                },
                "apiKeyHelper": MASKED,
                "Headers": [MASKED, {"b": MASKED}],
                "list": [{ "client_secret": { "value": MASKED, "n": MASKED } }]
            })
        );
    }

    #[test]
    fn a_changed_secret_keeps_the_digest_and_other_changes_do_not() {
        let redactor = Redactor::default();
        let digest = |text: &str, format| content_digest(format, text.as_bytes(), &redactor);
        let toml = |token: &str, model: &str| {
            format!("model = \"{model}\"\n[mcp_servers.m.env]\nAPI_TOKEN = \"{token}\"\n")
        };
        let base = digest(&toml("one", "a"), InputFormat::Toml);
        assert!(base.is_some());
        assert_eq!(base, digest(&toml("two", "a"), InputFormat::Toml));
        assert_ne!(base, digest(&toml("one", "b"), InputFormat::Toml));
        // Formatting and key order do not matter, content does.
        let json = digest(r#"{"env":{"K":"1"},"model":"x"}"#, InputFormat::Json);
        assert_eq!(
            json,
            digest(
                "{ \"model\": \"x\", \"env\": {\"K\": \"2\"} }",
                InputFormat::Json
            )
        );
        assert_ne!(
            json,
            digest(r#"{"env":{"K2":"1"},"model":"x"}"#, InputFormat::Json)
        );
        // A file that cannot be parsed is not hashed.
        assert_eq!(digest("{ not json", InputFormat::Json), None);
        assert_eq!(digest("= not toml", InputFormat::Toml), None);
        // Codex's trusted folders do not change its configuration's digest.
        let trusting = |folder: &str| {
            format!("model = \"m\"\n[projects.'{folder}']\ntrust_level = \"trusted\"\n")
        };
        let config = digest(&trusting("/src/a"), InputFormat::CodexConfig);
        assert!(config.is_some());
        assert_eq!(
            config,
            digest(&trusting("/src/b"), InputFormat::CodexConfig)
        );
        assert_ne!(
            digest(&trusting("/src/a"), InputFormat::Toml),
            digest(&trusting("/src/b"), InputFormat::Toml)
        );
        // Known secrets are masked in plain text too.
        redactor.add("sk-1234");
        assert_eq!(
            digest("use sk-1234 here", InputFormat::Plain),
            digest("use ******* here", InputFormat::Plain)
        );
        assert_ne!(
            digest("use it here", InputFormat::Plain),
            digest("use them here", InputFormat::Plain)
        );
    }

    #[test]
    fn formats_and_skipped_files() {
        assert_eq!(InputFormat::for_file_name("a.TOML"), InputFormat::Toml);
        assert_eq!(InputFormat::for_file_name("plugin.json"), InputFormat::Json);
        assert_eq!(InputFormat::for_file_name("SKILL.md"), InputFormat::Plain);
        assert!(is_skipped_file("auth.json"));
        assert!(is_skipped_file(".Credentials.json"));
        assert!(is_skipped_file(".env.local"));
        assert!(!is_skipped_file("settings.json"));
        assert!(!is_skipped_file(".envrc-notes.md"));
    }

    #[test]
    fn claude_code_inputs_are_labelled_without_paths() {
        let inputs = claude_code_inputs(
            Path::new("/home/me/.claude"),
            Some(Path::new("/etc/claude-code")),
            Path::new("/home/me/project"),
        );
        let labels: Vec<&str> = inputs.iter().map(|i| i.label.as_str()).collect();
        assert_eq!(
            labels,
            [
                "claude-config/settings.json",
                "claude-config/CLAUDE.md",
                "claude-config/rules",
                "claude-config/skills",
                "claude-config/agents",
                "managed/managed-settings.json",
                "managed/managed-settings.d",
                "managed/managed-mcp.json",
                "workspace/.claude/settings.json",
                "workspace/.claude/settings.local.json",
                "workspace/CLAUDE.md",
                "workspace/.mcp.json"
            ]
        );
        assert!(labels.iter().all(|l| !l.contains("/home/me")));
        assert_eq!(
            inputs[8].path,
            Path::new("/home/me/project")
                .join(".claude")
                .join("settings.json")
        );
        assert!(
            inputs.iter().all(
                |i| !i.path.ends_with(".credentials.json") && !i.path.ends_with(".claude.json")
            )
        );
    }
}
