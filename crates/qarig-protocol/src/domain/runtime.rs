use std::borrow::Cow;
use std::fmt;
use std::str::FromStr;

use schemars::{JsonSchema, Schema, SchemaGenerator, json_schema};
use serde::{Deserialize, Deserializer, Serialize, Serializer, de};

/// The runtime that drives an agent: `codex`, `claude-code`, or `acp:<name>` for any agent
/// that speaks the Agent Client Protocol (for example `acp:gemini`).
///
/// Serialised as that string. There is no other kind of agent: those other than Codex and
/// Claude Code are added by speaking ACP (ADR 0017). `command` stands for no agent at all: the
/// node runs a command itself (ADR 0033).
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum RuntimeId {
    /// OpenAI Codex, driven through `codex app-server`.
    Codex,
    /// Claude Code, driven through the user's own `claude` CLI in stream-json mode.
    ClaudeCode,
    /// An ACP agent. The name selects the agent's launch command on the node; it matches
    /// `[a-z0-9][a-z0-9._-]{0,63}`.
    Acp(String),
    /// No agent: a command (`qarig run`). An agent definition cannot use it.
    Command,
}

/// Errors when parsing a [`RuntimeId`].
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ParseRuntimeIdError {
    /// Not `codex`, `claude-code` or `acp:<name>`.
    #[error("unknown runtime `{0}`: expected `codex`, `claude-code` or `acp:<name>`")]
    Unknown(String),
    /// `acp:` followed by an invalid agent name.
    #[error("invalid ACP agent name `{0}`: expected 1-64 characters from a-z, 0-9, `.`, `_`, `-`")]
    InvalidAcpName(String),
}

impl RuntimeId {
    /// The prefix of ACP runtime ids.
    pub const ACP_PREFIX: &'static str = "acp:";

    /// Creates an ACP runtime id after validating the name.
    pub fn acp(name: impl Into<String>) -> Result<Self, ParseRuntimeIdError> {
        let name = name.into();
        if is_valid_acp_name(&name) {
            Ok(Self::Acp(name))
        } else {
            Err(ParseRuntimeIdError::InvalidAcpName(name))
        }
    }

    /// The canonical string form.
    pub fn as_str(&self) -> Cow<'_, str> {
        match self {
            Self::Codex => Cow::Borrowed("codex"),
            Self::ClaudeCode => Cow::Borrowed("claude-code"),
            Self::Command => Cow::Borrowed("command"),
            Self::Acp(name) => Cow::Owned(format!("{}{name}", Self::ACP_PREFIX)),
        }
    }
}

fn is_valid_acp_name(name: &str) -> bool {
    crate::ids::is_simple_name(name)
}

impl fmt::Display for RuntimeId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.as_str())
    }
}

impl FromStr for RuntimeId {
    type Err = ParseRuntimeIdError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "codex" => Ok(Self::Codex),
            "claude-code" => Ok(Self::ClaudeCode),
            "command" => Ok(Self::Command),
            _ => match s.strip_prefix(Self::ACP_PREFIX) {
                Some(name) => Self::acp(name),
                None => Err(ParseRuntimeIdError::Unknown(s.to_owned())),
            },
        }
    }
}

impl Serialize for RuntimeId {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.as_str())
    }
}

impl<'de> Deserialize<'de> for RuntimeId {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = Cow::<'de, str>::deserialize(deserializer)?;
        text.parse().map_err(de::Error::custom)
    }
}

impl JsonSchema for RuntimeId {
    fn schema_name() -> Cow<'static, str> {
        "RuntimeId".into()
    }

    fn json_schema(_: &mut SchemaGenerator) -> Schema {
        json_schema!({
            "description": "The runtime that drives an agent: `codex`, `claude-code` or `acp:<name>`; `command` runs none.",
            "type": "string",
            "pattern": "^(codex|claude-code|command|acp:[a-z0-9][a-z0-9._-]{0,63})$"
        })
    }
}

impl ts_rs::TS for RuntimeId {
    type WithoutGenerics = Self;
    type OptionInnerType = Self;

    fn name(_: &ts_rs::Config) -> String {
        "\"codex\" | \"claude-code\" | \"command\" | `acp:${string}`".to_owned()
    }

    fn inline(cfg: &ts_rs::Config) -> String {
        Self::name(cfg)
    }
}
