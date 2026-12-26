use std::collections::BTreeMap;
use std::fmt;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use ts_rs::TS;

use super::runtime::RuntimeId;
use super::secret::{SecretRefError, node_secret_refs};
use crate::Sha256Digest;
use crate::ids::{AgentName, Label, ResourceName};

/// The domain of definition snapshot hashes: `SHA-256("qarig agent def v1" || 0x00 ||
/// canonical JSON of the definition)`.
pub const AGENT_DEF_HASH_DOMAIN: &str = "qarig agent def v1";

/// Reasoning effort, passed through to the runtime as written (for example `low`,
/// `medium`, `high`). A runtime that does not support the value refuses the job instead of
/// approximating it.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema, TS)]
#[serde(transparent)]
pub struct Effort(String);

impl Effort {
    /// Creates an effort value.
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    /// The value as written.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::str::FromStr for Effort {
    type Err = std::convert::Infallible;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Ok(Self::new(value))
    }
}

impl fmt::Display for Effort {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// How much an agent may do on the node. Levels are ordered: `read-only` <
/// `workspace-write` < `full-access`. A node refuses a job whose level exceeds the node's
/// `max_permissions`.
///
/// Runtimes map the level to their own settings (Codex `sandbox` and `approvalPolicy`,
/// Claude Code `--permission-mode` and `--allowedTools`, ACP permission answers).
/// Unattended approval requests beyond the level are denied and recorded as a step.
#[derive(
    Debug,
    Clone,
    Copy,
    Default,
    PartialEq,
    Eq,
    Hash,
    PartialOrd,
    Ord,
    Serialize,
    Deserialize,
    JsonSchema,
    TS,
)]
#[serde(rename_all = "kebab-case")]
pub enum Permissions {
    /// Read files; no writes, no network beyond the model API.
    #[default]
    ReadOnly,
    /// Write inside the job's working directory.
    WorkspaceWrite,
    /// No sandbox. Only for nodes whose owner explicitly allows it.
    FullAccess,
}

impl Permissions {
    /// Whether this level is at most `max`.
    pub fn within(self, max: Permissions) -> bool {
        self <= max
    }
}

/// An operating system family.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "lowercase")]
#[non_exhaustive]
pub enum Platform {
    /// Microsoft Windows.
    Windows,
    /// Apple macOS.
    Macos,
    /// Linux.
    Linux,
}

impl Platform {
    /// The platform this program was compiled for, if it is one of the known families.
    pub const fn current() -> Option<Self> {
        if cfg!(target_os = "windows") {
            Some(Self::Windows)
        } else if cfg!(target_os = "macos") {
            Some(Self::Macos)
        } else if cfg!(target_os = "linux") {
            Some(Self::Linux)
        } else {
            None
        }
    }
}

// Definition snapshots sent to nodes use `SnapshotRequirements`, which ignores unknown
// keys. Keys keep their TOML spelling on every wire. (A plain comment: the doc comment
// goes into the MCP tools' schemas, which models read.)
/// What a job needs from a node. Used in agent definitions (`requires = { ... }`), as
/// additive overrides in a dispatch and in API views. Unknown keys are refused, so a
/// misspelt requirement is an error rather than a job that runs without its phone.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(default, deny_unknown_fields)]
pub struct Requirements {
    /// Exclusive resources the job holds while it runs (for example `phone`, `screen`).
    pub resources: Vec<ResourceName>,
    /// The operating system family the node must run.
    pub platform: Option<Platform>,
    /// Labels the node must carry (all of them).
    pub labels: Vec<Label>,
}

/// The requirements of a definition as carried in a snapshot (`start_job`). Like
/// [`Requirements`], but unknown keys are ignored (`docs/protocol.md` §1): a later minor
/// version may add requirement kinds without making older nodes fail to read `start_job`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct SnapshotRequirements {
    /// Exclusive resources.
    pub resources: Vec<ResourceName>,
    /// The operating system family.
    pub platform: Option<Platform>,
    /// Labels.
    pub labels: Vec<Label>,
}

impl From<&Requirements> for SnapshotRequirements {
    fn from(r: &Requirements) -> Self {
        Self {
            resources: r.resources.clone(),
            platform: r.platform,
            labels: r.labels.clone(),
        }
    }
}

/// Two requirement sets that cannot be combined.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RequirementConflict {
    /// The definition and the override name different platforms.
    #[error("platform conflict: the agent requires {base:?}, the dispatch requires {extra:?}")]
    Platform {
        /// The platform of the base requirements.
        base: Platform,
        /// The platform of the override.
        extra: Platform,
    },
}

impl Requirements {
    /// Whether nothing is required.
    pub fn is_empty(&self) -> bool {
        self.resources.is_empty() && self.platform.is_none() && self.labels.is_empty()
    }

    /// Combines these requirements with additive overrides: resources and labels are
    /// united (sorted, without duplicates); platforms must agree.
    pub fn merged(&self, extra: &Requirements) -> Result<Requirements, RequirementConflict> {
        let platform = match (self.platform, extra.platform) {
            (Some(base), Some(other)) if base != other => {
                return Err(RequirementConflict::Platform { base, extra: other });
            }
            (base, other) => base.or(other),
        };
        let mut resources: Vec<ResourceName> = self
            .resources
            .iter()
            .chain(&extra.resources)
            .cloned()
            .collect();
        resources.sort();
        resources.dedup();
        let mut labels: Vec<Label> = self.labels.iter().chain(&extra.labels).cloned().collect();
        labels.sort();
        labels.dedup();
        Ok(Requirements {
            resources,
            platform,
            labels,
        })
    }
}

/// Whether the agent must report a verdict.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema, TS,
)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum VerdictMode {
    /// No verdict is requested; the job only has an outcome.
    #[default]
    #[serde(rename = "none")]
    Off,
    /// The agent must report its verdict in a fixed format ([`super::VerdictReport`]):
    /// Codex `outputSchema`, Claude Code `--json-schema`, the last message for ACP agents.
    /// A missing or malformed report leaves the verdict empty; it does not fail the job.
    Structured,
}

/// An MCP server definition (`[mcp.<name>]` in `qarig.toml`; unknown keys are
/// refused). Exactly one of `command` (a stdio server started on the node) or `url` (a
/// streamable HTTP server) is set. Snapshots carry it as [`SnapshotMcpServer`].
///
/// `env` and `headers` values may contain `${node:NAME}` secret references, which only the
/// node resolves. Secret values reach MCP servers through environment variables only: for
/// a URL server the runtime passes the header value through an environment variable of
/// the agent CLI (Codex `bearer_token_env_var` / `env_http_headers`), never on a command
/// line or in a file.
///
/// An MCP server is started by the agent CLI outside the agent's command sandbox, so the
/// node's `max_permissions` does not apply to it; the node's MCP command allow-list does.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct McpServerDef {
    /// The program to start (stdio transport). Must be on the node's MCP command
    /// allow-list.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    /// Arguments for `command`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<String>,
    /// Environment variables for `command`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
    /// The server URL (streamable HTTP transport).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// HTTP headers for `url`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub headers: BTreeMap<String, String>,
}

/// An MCP server as carried in a snapshot (`start_job`). The same fields as
/// [`McpServerDef`], but unknown fields are ignored (`docs/protocol.md` §1), so a later
/// minor version can add MCP options without older nodes failing to read `start_job`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct SnapshotMcpServer {
    /// The program to start (stdio transport).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    /// Arguments for `command`.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<String>,
    /// Environment variables for `command`; values may contain `${node:NAME}`.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
    /// The server URL (streamable HTTP transport).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// HTTP headers for `url`; values may contain `${node:NAME}`.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub headers: BTreeMap<String, String>,
}

impl SnapshotMcpServer {
    /// The names of the `${node:NAME}` secrets its `env` and `headers` refer to, sorted,
    /// each once. A malformed reference is left out (the hub refuses such definitions, and
    /// the node cannot resolve it).
    pub fn secret_names(&self) -> Vec<&str> {
        let mut names: Vec<&str> = self
            .env
            .values()
            .chain(self.headers.values())
            .filter_map(|value| node_secret_refs(value).ok())
            .flatten()
            .collect();
        names.sort_unstable();
        names.dedup();
        names
    }
}

impl From<&McpServerDef> for SnapshotMcpServer {
    fn from(d: &McpServerDef) -> Self {
        Self {
            command: d.command.clone(),
            args: d.args.clone(),
            env: d.env.clone(),
            url: d.url.clone(),
            headers: d.headers.clone(),
        }
    }
}

/// An agent definition as written in `qarig.toml` (`[agents.<name>]`, architecture §4).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AgentDef {
    /// A one-line description shown to orchestrators by `list_agents`.
    #[serde(default)]
    pub description: Option<String>,
    /// The runtime that drives the agent.
    pub runtime: RuntimeId,
    /// The model; `None` uses the runtime's default.
    #[serde(default)]
    pub model: Option<String>,
    /// Reasoning effort; `None` uses the runtime's default.
    #[serde(default)]
    pub effort: Option<Effort>,
    /// Path of a Markdown file with the agent's instructions, relative to the directory
    /// of `qarig.toml`. The hub reads it at dispatch time into the snapshot.
    #[serde(default)]
    pub instructions: Option<String>,
    /// Names of skill bundles to load.
    #[serde(default)]
    pub skills: Vec<String>,
    /// Names of MCP servers (`[mcp.<name>]`) to start for each job.
    #[serde(default)]
    pub mcp: Vec<String>,
    /// What the agent may do.
    #[serde(default)]
    pub permissions: Permissions,
    /// What the job needs from a node.
    #[serde(default)]
    pub requires: Requirements,
    /// Whether a structured verdict is requested.
    #[serde(default)]
    pub verdict: VerdictMode,
    /// Whether the agent runs with the plugins and MCP servers of the machine's own Codex
    /// configuration (for example its computer use), which other jobs run without. Only for
    /// `codex` with `full-access`; anything else is a configuration error. The node must
    /// allow it as well (`[policy] allow_user_plugins`). ChatGPT apps stay switched off.
    #[serde(default)]
    pub user_plugins: bool,
}

/// A skill bundle as carried in a snapshot: its name and the content hash of the bundle
/// archive, which the node downloads from the hub's blob endpoint.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct SkillRef {
    /// The skill's name.
    pub name: String,
    /// SHA-256 of the bundle archive.
    pub sha256: Sha256Digest,
    /// Size of the bundle archive in bytes.
    pub size: u64,
}

/// The content of an agent definition with every reference resolved: instructions as
/// text, skills with content hashes, MCP servers in full. Secrets stay `${node:NAME}`
/// references. Unknown fields are ignored when reading it, so later minor versions can
/// add fields; new fields are optional and left out (or `null`) when unused, which keeps
/// the hash of existing definitions unchanged.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ResolvedAgentDef {
    /// The runtime that drives the agent.
    pub runtime: RuntimeId,
    /// The model; `None` uses the runtime's default.
    pub model: Option<String>,
    /// Reasoning effort; `None` uses the runtime's default.
    pub effort: Option<Effort>,
    /// The full instructions text.
    pub instructions: Option<String>,
    /// Skill bundles.
    pub skills: Vec<SkillRef>,
    /// MCP servers by name.
    pub mcp: BTreeMap<String, SnapshotMcpServer>,
    /// What the agent may do.
    pub permissions: Permissions,
    /// What the definition itself requires from a node. Dispatch overrides are not merged
    /// in here (they would give the same definition different hashes); the merged
    /// requirements of a job are in the hub's `jobs.requires_json` and its resources in
    /// `start_job.resources`.
    pub requires: SnapshotRequirements,
    /// Whether a structured verdict is requested.
    pub verdict: VerdictMode,
    /// Whether the agent runs with the plugins and MCP servers of the node's own Codex
    /// configuration (protocol 1.2; [`AgentDef::user_plugins`]). Left out when `false`, so
    /// definitions that do not use it keep their hash. The hub gives such a job only to a
    /// node that reports `userPlugins`: an older node would ignore this field.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub user_plugins: bool,
}

/// The immutable, content-hashed snapshot of the definition a job runs with. Stored by
/// the hub at dispatch (table `agent_defs`, append-only) and sent to the node in
/// `start_job`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct AgentDefSnapshot {
    /// The definition's name in `qarig.toml`.
    pub name: AgentName,
    /// Whether the definition was given inline instead of by name (needs an explicit CLI
    /// flag on the hub and `accept_inline_definitions` on the node).
    #[serde(default)]
    pub inline: bool,
    /// The definition's content hash ([`AgentDefSnapshot::compute_hash`]). The hub stores
    /// snapshots by it (table `agent_defs`); it is the definition key of analysis.
    pub hash: Sha256Digest,
    /// The resolved definition.
    pub definition: ResolvedAgentDef,
}

/// Errors in agent or MCP server definitions.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum DefinitionError {
    /// An MCP server sets both or neither of `command` and `url`.
    #[error("MCP server `{0}` must set exactly one of `command` or `url`")]
    McpTransport(String),
    /// `args` or `env` set for a URL server, or `headers` for a command server.
    #[error("MCP server `{0}` mixes options of the stdio and HTTP transports")]
    McpMixedOptions(String),
    /// A malformed `${node:NAME}` reference.
    #[error("MCP server `{server}`, `{key}`: {source}")]
    SecretRef {
        /// The MCP server.
        server: String,
        /// The environment variable or header.
        key: String,
        /// What is wrong.
        #[source]
        source: SecretRefError,
    },
    /// An agent refers to an MCP server that is not defined.
    #[error("agent `{agent}` refers to undefined MCP server `{server}`")]
    UnknownMcpServer {
        /// The agent.
        agent: String,
        /// The missing server.
        server: String,
    },
    /// `user_plugins` for an agent that cannot have it.
    #[error(
        "agent `{0}`: `user_plugins = true` needs `runtime = \"codex\"` and \
         `permissions = \"full-access\"`"
    )]
    UserPlugins(String),
    /// `command` is no agent.
    #[error("agent `{0}`: `command` is no agent's runtime; commands are run with `qarig run`")]
    NoAgent(String),
    /// The snapshot could not be serialised for hashing.
    #[error("cannot serialise the definition: {0}")]
    Serialize(#[from] serde_json::Error),
    /// A snapshot received in `start_job` has no `hash` or `definition`, or its hash does
    /// not match the definition as received.
    #[error("the definition snapshot's hash does not match its content")]
    HashMismatch,
}

impl McpServerDef {
    /// Checks the transport options and the syntax of secret references.
    pub fn validate(&self, name: &str) -> Result<(), DefinitionError> {
        match (&self.command, &self.url) {
            (Some(_), None) => {
                if !self.headers.is_empty() {
                    return Err(DefinitionError::McpMixedOptions(name.to_owned()));
                }
            }
            (None, Some(_)) => {
                if !self.args.is_empty() || !self.env.is_empty() {
                    return Err(DefinitionError::McpMixedOptions(name.to_owned()));
                }
            }
            _ => return Err(DefinitionError::McpTransport(name.to_owned())),
        }
        for (key, value) in self.env.iter().chain(&self.headers) {
            node_secret_refs(value).map_err(|source| DefinitionError::SecretRef {
                server: name.to_owned(),
                key: key.clone(),
                source,
            })?;
        }
        Ok(())
    }
}

impl AgentDef {
    /// Checks options that depend on each other: `user_plugins` needs Codex and
    /// `full-access`, because Codex refuses plugin calls that need an approval at lower
    /// levels.
    pub fn validate(&self, name: &AgentName) -> Result<(), DefinitionError> {
        if self.user_plugins
            && !(self.runtime == RuntimeId::Codex && self.permissions == Permissions::FullAccess)
        {
            return Err(DefinitionError::UserPlugins(name.to_string()));
        }
        if self.runtime == RuntimeId::Command {
            return Err(DefinitionError::NoAgent(name.to_string()));
        }
        Ok(())
    }
}

impl AgentDefSnapshot {
    /// Creates a snapshot and computes its hash.
    pub fn new(
        name: AgentName,
        inline: bool,
        definition: ResolvedAgentDef,
    ) -> Result<Self, DefinitionError> {
        let hash = Self::compute_hash(&definition)?;
        Ok(Self {
            name,
            inline,
            hash,
            definition,
        })
    }

    /// The content hash of a definition:
    /// `SHA-256("qarig agent def v1" || 0x00 || canonical JSON)`, where the canonical
    /// JSON ([`crate::canonical_json`]) sorts keys and leaves out `null`, `[]` and `{}`
    /// members. Any implementation can compute it from the JSON value
    /// (`docs/protocol.md`, "Canonical JSON", has a test vector).
    pub fn compute_hash(definition: &ResolvedAgentDef) -> Result<Sha256Digest, DefinitionError> {
        let value = serde_json::to_value(definition)?;
        Ok(Self::hash_of_value(&value))
    }

    /// The content hash of a definition given as a JSON value, including fields this
    /// version does not know.
    pub fn hash_of_value(definition: &serde_json::Value) -> Sha256Digest {
        Sha256Digest::of_json(AGENT_DEF_HASH_DOMAIN, definition)
    }

    /// Checks a snapshot as received, before it is parsed into this crate's types: the
    /// `hash` of the JSON object `agent` (the `agent` field of `start_job`) must match its
    /// `definition` value, unknown fields included. A node verifies here rather than on
    /// the parsed [`ResolvedAgentDef`], which drops fields a newer hub may have added.
    pub fn verify_received(agent: &serde_json::Value) -> Result<(), DefinitionError> {
        let hash = agent
            .get("hash")
            .and_then(serde_json::Value::as_str)
            .and_then(|h| h.parse::<Sha256Digest>().ok())
            .ok_or(DefinitionError::HashMismatch)?;
        let definition = agent
            .get("definition")
            .ok_or(DefinitionError::HashMismatch)?;
        if Self::hash_of_value(definition) == hash {
            Ok(())
        } else {
            Err(DefinitionError::HashMismatch)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requirements_merge() {
        let base = Requirements {
            resources: vec![ResourceName::new("phone")],
            platform: Some(Platform::Windows),
            labels: vec![Label::new("android")],
        };
        let extra = Requirements {
            resources: vec![ResourceName::new("screen"), ResourceName::new("phone")],
            platform: None,
            labels: vec![],
        };
        let merged = base.merged(&extra).unwrap_or_default();
        assert_eq!(
            merged.resources,
            vec![ResourceName::new("phone"), ResourceName::new("screen")]
        );
        assert_eq!(merged.platform, Some(Platform::Windows));
        let conflicting = Requirements {
            platform: Some(Platform::Macos),
            ..Requirements::default()
        };
        assert!(base.merged(&conflicting).is_err());
    }

    #[test]
    fn permissions_are_ordered() {
        assert!(Permissions::ReadOnly.within(Permissions::WorkspaceWrite));
        assert!(!Permissions::FullAccess.within(Permissions::WorkspaceWrite));
    }

    #[test]
    fn mcp_validation() {
        let stdio = McpServerDef {
            command: Some("npx".into()),
            env: BTreeMap::from([("TOKEN".into(), "${node:MOBILE_TOKEN}".into())]),
            ..McpServerDef::default()
        };
        assert!(stdio.validate("mobile").is_ok());
        let neither = McpServerDef::default();
        assert!(neither.validate("x").is_err());
        let bad_secret = McpServerDef {
            command: Some("npx".into()),
            env: BTreeMap::from([("TOKEN".into(), "${node:".into())]),
            ..McpServerDef::default()
        };
        assert!(bad_secret.validate("x").is_err());
    }
}
