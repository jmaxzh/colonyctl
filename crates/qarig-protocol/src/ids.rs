//! Identifier newtypes.
//!
//! Every identifier serialises as its inner value (`serde(transparent)`): integers as
//! JSON numbers, strings and UUIDs as JSON strings. Names that end up in configuration,
//! file systems or scheduling ([`ResourceName`], [`RepoName`], [`Label`], [`ArtifactName`], [`CheckId`])
//! are checked
//! when they are deserialised.

use std::borrow::Cow;
use std::fmt;
use std::num::ParseIntError;
use std::str::FromStr;

use schemars::{JsonSchema, Schema, SchemaGenerator, json_schema};
use serde::{Deserialize, Deserializer, Serialize, de};
use ts_rs::TS;
use uuid::Uuid;

macro_rules! string_id {
    ($(#[$meta:meta])* $name:ident) => {
        $(#[$meta])*
        #[derive(
            Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize, JsonSchema, TS,
        )]
        #[serde(transparent)]
        pub struct $name(String);

        impl $name {
            /// Creates the identifier from a string. No validation is applied.
            pub fn new(value: impl Into<String>) -> Self {
                Self(value.into())
            }

            /// Returns the identifier as a string slice.
            pub fn as_str(&self) -> &str {
                &self.0
            }

            /// Returns the inner string.
            pub fn into_inner(self) -> String {
                self.0
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(&self.0)
            }
        }

        impl From<String> for $name {
            fn from(value: String) -> Self {
                Self(value)
            }
        }

        impl From<&str> for $name {
            fn from(value: &str) -> Self {
                Self(value.to_owned())
            }
        }

        impl AsRef<str> for $name {
            fn as_ref(&self) -> &str {
                &self.0
            }
        }
    };
}

/// A name that is checked when deserialised. `new` does not check (for values the
/// program builds itself); [`FromStr`] and deserialisation do.
macro_rules! checked_name {
    ($(#[$meta:meta])* $name:ident, check = $check:path, schema = $schema:tt) => {
        $(#[$meta])*
        #[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, TS)]
        #[serde(transparent)]
        pub struct $name(String);

        impl $name {
            /// Creates the name without checking it. Use [`FromStr`] for untrusted input.
            pub fn new(value: impl Into<String>) -> Self {
                Self(value.into())
            }

            /// Returns the name as a string slice.
            pub fn as_str(&self) -> &str {
                &self.0
            }

            /// Returns the inner string.
            pub fn into_inner(self) -> String {
                self.0
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(&self.0)
            }
        }

        impl From<&str> for $name {
            fn from(value: &str) -> Self {
                Self(value.to_owned())
            }
        }

        impl AsRef<str> for $name {
            fn as_ref(&self) -> &str {
                &self.0
            }
        }

        impl FromStr for $name {
            type Err = InvalidName;

            fn from_str(s: &str) -> Result<Self, Self::Err> {
                if $check(s) {
                    Ok(Self(s.to_owned()))
                } else {
                    Err(InvalidName {
                        kind: stringify!($name),
                        value: s.to_owned(),
                    })
                }
            }
        }

        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                let text = Cow::<'de, str>::deserialize(deserializer)?;
                text.parse().map_err(de::Error::custom)
            }
        }

        impl JsonSchema for $name {
            fn schema_name() -> Cow<'static, str> {
                stringify!($name).into()
            }

            fn json_schema(_: &mut SchemaGenerator) -> Schema {
                json_schema!($schema)
            }
        }
    };
}

/// A name that does not have the required form.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("invalid {kind} `{value}`")]
pub struct InvalidName {
    /// What kind of name.
    pub kind: &'static str,
    /// The value.
    pub value: String,
}

/// `[a-z0-9][a-z0-9._-]{0,63}`: resource names, labels and ACP agent names.
pub(crate) fn is_simple_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= 64
        && (bytes[0].is_ascii_lowercase() || bytes[0].is_ascii_digit())
        && bytes.iter().all(|b| {
            b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'_' | b'-')
        })
}

/// A single path component for display: 1 to 255 bytes, no `/`, `\`, `:` or NUL, not
/// `.` or `..`.
fn is_artifact_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 255
        && name != "."
        && name != ".."
        && !name.contains(['/', '\\', ':', '\0'])
}

/// `[A-Za-z0-9._-]{1,32}`: ids of checks.
fn is_check_id(name: &str) -> bool {
    (1..=32).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

macro_rules! int_id {
    ($(#[$meta:meta])* $name:ident($int:ty)) => {
        $(#[$meta])*
        #[derive(
            Debug,
            Clone,
            Copy,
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
        #[serde(transparent)]
        pub struct $name($int);

        impl $name {
            /// Creates the identifier from its numeric value.
            pub const fn new(value: $int) -> Self {
                Self(value)
            }

            /// Returns the numeric value.
            pub const fn get(self) -> $int {
                self.0
            }

            /// Returns the next value, or `None` on overflow.
            pub const fn checked_next(self) -> Option<Self> {
                match self.0.checked_add(1) {
                    Some(value) => Some(Self(value)),
                    None => None,
                }
            }
        }

        impl From<$int> for $name {
            fn from(value: $int) -> Self {
                Self(value)
            }
        }
    };
}

macro_rules! uuid_id {
    ($(#[$meta:meta])* $name:ident) => {
        $(#[$meta])*
        #[derive(
            Debug,
            Clone,
            Copy,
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
        #[serde(transparent)]
        pub struct $name(Uuid);

        impl $name {
            /// Creates a new random identifier (UUID version 4).
            pub fn new_random() -> Self {
                Self(Uuid::new_v4())
            }

            /// Wraps an existing UUID.
            pub const fn from_uuid(value: Uuid) -> Self {
                Self(value)
            }

            /// Returns the UUID.
            pub const fn as_uuid(&self) -> &Uuid {
                &self.0
            }

            /// Returns the 16 bytes of the UUID in network byte order.
            pub const fn as_bytes(&self) -> &[u8; 16] {
                self.0.as_bytes()
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                fmt::Display::fmt(&self.0.hyphenated(), f)
            }
        }

        impl FromStr for $name {
            type Err = uuid::Error;

            fn from_str(s: &str) -> Result<Self, Self::Err> {
                Uuid::parse_str(s).map(Self)
            }
        }
    };
}

// The hub keeps the next job id in a persistent counter. When a node reports a higher
// job id than the hub has assigned (`authenticate.highestJobId`), the hub has lost state
// (for example it was restored from a backup) and raises the counter above it, so a job
// id is never given to two different jobs. (A plain comment: the doc comment goes into
// the MCP tools' schemas, which models read.)
int_id! {
    /// A job, assigned by the hub in dispatch order starting at 1. Shown to people as `#N`.
    JobId(u64)
}

impl fmt::Display for JobId {
    /// Formats the job as `#N`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "#{}", self.0)
    }
}

impl FromStr for JobId {
    type Err = ParseIntError;

    /// Parses `#N` or `N`.
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let digits = s.strip_prefix('#').unwrap_or(s);
        digits.parse().map(Self)
    }
}

int_id! {
    /// The number of an attempt within its job. The first attempt is 1; a retry is a new
    /// attempt with the next number.
    AttemptNo(u32)
}

impl AttemptNo {
    /// The first attempt of every job.
    pub const FIRST: Self = Self(1);
}

impl fmt::Display for AttemptNo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.0, f)
    }
}

int_id! {
    /// The hub's lease epoch for an assignment, taken from one hub-wide persistent counter:
    /// every assignment of any job gets a new, higher epoch. Nodes reject `start_job` with
    /// an epoch older than one they know for that job.
    ///
    /// On a node, an epoch identifies one attempt (launch record, job directory, raw
    /// archive). When a node reports a higher epoch than the hub has assigned
    /// (`authenticate.highestLeaseEpoch`), the hub has lost state and raises its counter
    /// above it, so after a restore new assignments never reuse an epoch the node knows.
    LeaseEpoch(u64)
}

int_id! {
    /// The generation of a node's event stream. The node increments it in its outbox every
    /// time the node program starts; the hub refuses connections whose generation is lower
    /// than the highest it has seen for the stream.
    Generation(u32)
}

int_id! {
    /// The sequence number of an event in a node's event stream. Assigned by the node when
    /// the event is committed to its outbox; strictly increasing within a stream, starting
    /// at 1, never reused.
    Seq(u64)
}

string_id! {
    /// A task: one unit of an orchestrator's work that groups jobs. Defaults to the
    /// dispatching session (`<dispatcher kind>:<session id>`) and can be set explicitly.
    TaskId
}

string_id! {
    /// A node's name. Assigned by the hub when the node's token is created; the node never
    /// chooses its own name on the wire. Generic names such as `win-laptop` or `mac-mini`
    /// are typical.
    NodeName
}

string_id! {
    /// The name of an agent definition (`[agents.<name>]` in `qarig.toml`).
    AgentName
}

checked_name! {
    /// The name of a repository registered in `node.toml` (`[repos.<name>]`):
    /// `[a-z0-9][a-z0-9._-]{0,63}`, which can start the name of a worktree's directory on
    /// every platform.
    RepoName,
    check = is_simple_name,
    schema = {
        "description": "The name of a repository registered on nodes (`[repos.<name>]`): `[a-z0-9][a-z0-9._-]{0,63}`.",
        "type": "string",
        "pattern": "^[a-z0-9][a-z0-9._-]{0,63}$"
    }
}

checked_name! {
    /// The name of an exclusive resource attached to a node, for example `phone` or
    /// `screen`: `[a-z0-9][a-z0-9._-]{0,63}`.
    ResourceName,
    check = is_simple_name,
    schema = {
        "description": "The name of an exclusive resource on a node: `[a-z0-9][a-z0-9._-]{0,63}`.",
        "type": "string",
        "pattern": "^[a-z0-9][a-z0-9._-]{0,63}$"
    }
}

checked_name! {
    /// A scheduling label of a node, for example `android` or `gpu`:
    /// `[a-z0-9][a-z0-9._-]{0,63}`.
    Label,
    check = is_simple_name,
    schema = {
        "description": "A scheduling label: `[a-z0-9][a-z0-9._-]{0,63}`.",
        "type": "string",
        "pattern": "^[a-z0-9][a-z0-9._-]{0,63}$"
    }
}

checked_name! {
    /// The display name of an artifact, for example `protocol.ndjson`: a single path
    /// component of 1 to 255 bytes without `/`, `\`, `:` or NUL, and not `.` or `..`.
    ///
    /// It is for people only: whoever writes an artifact to a file names the file after
    /// the artifact's SHA-256, never after this name.
    ArtifactName,
    check = is_artifact_name,
    schema = {
        "description": "The display name of an artifact: one path component without `/`, `\\`, `:` or NUL, not `.` or `..`.",
        "type": "string",
        "minLength": 1,
        "maxLength": 255,
        "pattern": "^[^/\\\\:\\u0000]+$",
        "not": { "enum": [".", ".."] }
    }
}

checked_name! {
    /// The id of a check in its job, for example `A1`: `[A-Za-z0-9._-]{1,32}`.
    CheckId,
    check = is_check_id,
    schema = {
        "description": "The id of a check in its job, for example `A1`: `[A-Za-z0-9._-]{1,32}`.",
        "type": "string",
        "pattern": "^[A-Za-z0-9._-]{1,32}$"
    }
}

string_id! {
    /// The operating system's boot identifier on a node. Changes on every reboot; process
    /// identities are only comparable within one boot.
    BootId
}

string_id! {
    /// An idempotency key chosen by the client for a dispatch. Dispatching twice with the
    /// same key returns the first job.
    ClientRequestId
}

string_id! {
    /// An agent session: a Codex thread id, a Claude Code session id or an ACP session id.
    /// Also used for the dispatching orchestrator's session.
    SessionId
}

string_id! {
    /// A turn inside an agent session, as reported by the runtime (for example the Codex
    /// `turn_id` attached to MCP tool calls).
    TurnId
}

uuid_id! {
    /// A message for the agent of a running job, given by the hub. The node takes each only once.
    MessageId
}

uuid_id! {
    /// A node's event stream. Created together with the node's outbox; replaced when the
    /// outbox is recreated or found to have been restored from a copy.
    StreamId
}

uuid_id! {
    /// An installation instance of a hub or a node. Created with its data directory; a
    /// changed instance makes the other side reconcile before new work is assigned.
    ///
    /// The hub's instance id is stored in its database, so restoring the database from a
    /// backup restores the old id too. The hub therefore does not rely on it to notice a
    /// restore: it compares what nodes report in `authenticate` (`ackedSeq`,
    /// `highestLeaseEpoch`, `highestJobId`) with its records and, when a node is ahead,
    /// replaces its instance id with a new one (see `docs/protocol.md`, reconciliation).
    InstanceId
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn job_id_display_and_parse() {
        let id = JobId::new(1041);
        assert_eq!(id.to_string(), "#1041");
        assert_eq!("#1041".parse::<JobId>().ok(), Some(id));
        assert_eq!("1041".parse::<JobId>().ok(), Some(id));
        assert!("#x".parse::<JobId>().is_err());
        assert_eq!(serde_json::to_string(&id).ok().as_deref(), Some("1041"));
    }

    #[test]
    fn checked_names() {
        assert!("phone".parse::<ResourceName>().is_ok());
        assert!("my-app".parse::<RepoName>().is_ok());
        assert!("../my-app".parse::<RepoName>().is_err());
        assert!("Phone".parse::<ResourceName>().is_err());
        assert!(serde_json::from_str::<Label>("\"gpu-2\"").is_ok());
        assert!(serde_json::from_str::<Label>("\"-x\"").is_err());
        assert!("protocol.ndjson".parse::<ArtifactName>().is_ok());
        for bad in ["", ".", "..", "../x", "a/b", "a\\b", "c:x", "a\0b"] {
            assert!(bad.parse::<ArtifactName>().is_err(), "{bad:?}");
        }
        assert!("x".repeat(256).parse::<ArtifactName>().is_err());
    }

    #[test]
    fn checked_next_overflows_to_none() {
        assert_eq!(Seq::new(1).checked_next(), Some(Seq::new(2)));
        assert_eq!(Seq::new(u64::MAX).checked_next(), None);
    }
}
