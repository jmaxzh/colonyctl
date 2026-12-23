//! Mutual authentication of hub and node (ADR 0014).
//!
//! Both sides hold a key derived from the node token ([`NodeAuthKey`]); the hub stores
//! only that derived key, never the token. Each side sends a fresh 32-byte nonce and proves
//! knowledge of the key with an HMAC-SHA256 over a domain-separated transcript that binds
//! both nonces, both instance ids, the token id, both protocol versions and the node's
//! stream position ([`AuthTranscript`]). The role label differs for the two proofs, so a
//! proof can neither be replayed (fresh nonces) nor reflected (different role).
//!
//! The exact byte layout is specified in `docs/protocol.md` and pinned by a test vector.

use std::borrow::Cow;
use std::fmt;
use std::str::FromStr;

use hmac::{Hmac, KeyInit, Mac};
use schemars::{JsonSchema, Schema, SchemaGenerator, json_schema};
use serde::{Deserialize, Deserializer, Serialize, Serializer, de};
use sha2::{Digest, Sha256};

use super::ProtocolVersion;
use crate::ids::{BootId, Generation, InstanceId, StreamId};

/// The domain separation string of the transcript (first field of every MAC input).
pub const AUTH_TRANSCRIPT_DOMAIN: &str = "colonyctl node auth v1";

/// The domain separation string of the key derivation.
pub const AUTH_KEY_DOMAIN: &str = "colonyctl node auth key v1";

/// The prefix of a node token.
pub const NODE_TOKEN_PREFIX: &str = "cnode1";

/// Errors in authentication.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum AuthError {
    /// The proof does not match.
    #[error("authentication proof does not match")]
    BadProof,
    /// The HMAC key was rejected (cannot happen with 32-byte keys).
    #[error("invalid HMAC key length")]
    KeyLength,
}

/// A malformed token, key, nonce or proof.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("malformed {0}")]
pub struct ParseAuthError(pub(crate) &'static str);

macro_rules! hex32 {
    ($(#[$meta:meta])* $name:ident, $what:literal, redacted = $redacted:literal) => {
        $(#[$meta])*
        #[derive(Clone, Copy, PartialEq, Eq, Hash)]
        pub struct $name([u8; 32]);

        impl $name {
            /// Wraps raw bytes.
            pub const fn from_bytes(bytes: [u8; 32]) -> Self {
                Self(bytes)
            }

            /// The raw bytes.
            pub const fn as_bytes(&self) -> &[u8; 32] {
                &self.0
            }

            /// The value as 64 lowercase hexadecimal characters.
            pub fn to_hex(&self) -> String {
                hex::encode(self.0)
            }
        }

        impl fmt::Debug for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                if $redacted {
                    write!(f, "{}(<redacted>)", stringify!($name))
                } else {
                    write!(f, "{}({})", stringify!($name), self.to_hex())
                }
            }
        }

        impl FromStr for $name {
            type Err = ParseAuthError;

            fn from_str(s: &str) -> Result<Self, Self::Err> {
                if s.len() != 64 || s.bytes().any(|b| b.is_ascii_uppercase()) {
                    return Err(ParseAuthError($what));
                }
                let mut bytes = [0u8; 32];
                hex::decode_to_slice(s, &mut bytes).map_err(|_| ParseAuthError($what))?;
                Ok(Self(bytes))
            }
        }

        impl Serialize for $name {
            fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                serializer.serialize_str(&self.to_hex())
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
                json_schema!({
                    "description": concat!("A ", $what, ": 32 bytes as 64 lowercase hexadecimal characters."),
                    "type": "string",
                    "pattern": "^[0-9a-f]{64}$"
                })
            }
        }
    };
}

/// Also used for the API's hub proof (`crate::api::HubChallenge`, `crate::api::HubProof`).
pub(crate) use hex32;

hex32! {
    /// A 32-byte random value chosen by one side for one handshake.
    Nonce, "nonce", redacted = false
}

hex32! {
    /// An HMAC-SHA256 proof.
    AuthProof, "authentication proof", redacted = false
}

hex32! {
    /// The key both sides use for authentication, derived from the node token:
    /// `SHA-256(AUTH_KEY_DOMAIN || 0x00 || token secret)`. The hub stores this value, not
    /// the token. Its `Debug` output is redacted.
    NodeAuthKey, "node authentication key", redacted = true
}

hex32! {
    /// The bearer token of the blob endpoint, sent in `welcome`: 32 bytes from a CSPRNG.
    /// The hub binds it to the node and the connection; it stops working when the
    /// connection closes or the node's token is revoked. Compare it with
    /// [`BlobToken::ct_eq`]. Its `Debug` output is redacted.
    BlobToken, "blob token", redacted = true
}

hex32! {
    /// The installation's key for account HMACs (`HMAC-SHA256(key, account id)`), sent to
    /// nodes in `welcome` so that account ids are turned into HMACs on the node and never
    /// leave it. The hub keeps it in a user-only file outside its database. Its `Debug`
    /// output is redacted.
    AccountHmacKey, "account HMAC key", redacted = true
}

hex32! {
    /// An agent account as it appears outside the node: `HMAC-SHA256(account HMAC key,
    /// account id)` ([`AccountHmacKey::account_hmac`]). Every node of an installation
    /// computes the same value for one account.
    AccountHmac, "account HMAC", redacted = false
}

impl Nonce {
    /// A fresh nonce from the operating system's CSPRNG (through `rand`'s thread RNG).
    pub fn random() -> Self {
        let mut bytes = [0u8; 32];
        rand::fill(&mut bytes[..]);
        Self(bytes)
    }
}

impl BlobToken {
    /// A fresh token from the operating system's CSPRNG.
    pub fn random() -> Self {
        let mut bytes = [0u8; 32];
        rand::fill(&mut bytes[..]);
        Self(bytes)
    }

    /// Compares two tokens in constant time.
    pub fn ct_eq(&self, other: &Self) -> bool {
        use subtle::ConstantTimeEq;
        self.0.ct_eq(&other.0).into()
    }
}

impl AccountHmacKey {
    /// A fresh key from the operating system's CSPRNG.
    pub fn random() -> Self {
        let mut bytes = [0u8; 32];
        rand::fill(&mut bytes[..]);
        Self(bytes)
    }

    /// `HMAC-SHA256(key, account id)` as 64 lowercase hexadecimal characters: the only
    /// form in which an agent account appears outside the node.
    pub fn account_hmac(&self, account_id: &str) -> Result<String, AuthError> {
        let mut mac = Hmac::<Sha256>::new_from_slice(&self.0).map_err(|_| AuthError::KeyLength)?;
        mac.update(account_id.as_bytes());
        Ok(hex::encode(mac.finalize().into_bytes()))
    }
}

impl NodeAuthKey {
    /// Derives the key from a token.
    pub fn derive(token: &NodeToken) -> Self {
        let mut hasher = Sha256::new();
        hasher.update(AUTH_KEY_DOMAIN.as_bytes());
        hasher.update([0u8]);
        hasher.update(token.secret);
        Self(hasher.finalize().into())
    }
}

/// The public part of a node token: 16 lowercase hexadecimal characters. The hub maps it
/// to the node's name; it is not secret.
#[derive(
    Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize, JsonSchema,
)]
#[serde(transparent)]
pub struct TokenId(String);

impl TokenId {
    /// Wraps a token id. No validation is applied.
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    /// The id as a string slice.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for TokenId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// A node token: `cnode1.<16 hex id>.<64 hex secret>`. Created by the hub, handed to the
/// node through a file or stdin (never the command line), stored on the node in a
/// user-only file. Its `Debug` output is redacted and it has no `Display`; use
/// [`NodeToken::expose`] to write it out deliberately.
#[derive(Clone, PartialEq, Eq)]
pub struct NodeToken {
    id: TokenId,
    secret: [u8; 32],
}

impl NodeToken {
    /// Generates a new token with a random id and secret.
    pub fn generate() -> Self {
        let mut id = [0u8; 8];
        let mut secret = [0u8; 32];
        rand::fill(&mut id[..]);
        rand::fill(&mut secret[..]);
        Self {
            id: TokenId(hex::encode(id)),
            secret,
        }
    }

    /// The token's public id.
    pub fn id(&self) -> &TokenId {
        &self.id
    }

    /// The token in its textual form, including the secret.
    pub fn expose(&self) -> String {
        format!(
            "{NODE_TOKEN_PREFIX}.{}.{}",
            self.id.0,
            hex::encode(self.secret)
        )
    }

    /// The key derived from this token.
    pub fn auth_key(&self) -> NodeAuthKey {
        NodeAuthKey::derive(self)
    }
}

impl fmt::Debug for NodeToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "NodeToken({}, <redacted>)", self.id.0)
    }
}

impl FromStr for NodeToken {
    type Err = ParseAuthError;

    /// Parses `cnode1.<id>.<secret>`; surrounding whitespace is ignored.
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        const ERR: ParseAuthError = ParseAuthError("node token");
        let mut parts = s.trim().split('.');
        let (Some(prefix), Some(id), Some(secret), None) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            return Err(ERR);
        };
        let is_lower_hex = |t: &str| {
            t.bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        };
        if prefix != NODE_TOKEN_PREFIX
            || id.len() != 16
            || !is_lower_hex(id)
            || !is_lower_hex(secret)
        {
            return Err(ERR);
        }
        let mut bytes = [0u8; 32];
        hex::decode_to_slice(secret, &mut bytes).map_err(|_| ERR)?;
        Ok(Self {
            id: TokenId(id.to_owned()),
            secret: bytes,
        })
    }
}

/// Which side a proof is for. Part of the MAC input, so a hub proof is never a valid node
/// proof.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthRole {
    /// The proof the hub sends in `challenge`.
    Hub,
    /// The proof the node sends in `authenticate`.
    Node,
}

impl AuthRole {
    /// The label written into the transcript: `hub` or `node`.
    pub const fn label(self) -> &'static str {
        match self {
            Self::Hub => "hub",
            Self::Node => "node",
        }
    }
}

/// Everything both proofs bind. Built by both sides from `hello` and `challenge`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthTranscript {
    /// From `hello`.
    pub token_id: TokenId,
    /// From `hello`.
    pub node_version: ProtocolVersion,
    /// From `challenge`.
    pub hub_version: ProtocolVersion,
    /// From `hello`.
    pub node_nonce: Nonce,
    /// From `challenge`.
    pub hub_nonce: Nonce,
    /// From `hello`.
    pub node_instance: InstanceId,
    /// From `challenge`.
    pub hub_instance: InstanceId,
    /// From `hello`.
    pub boot_id: BootId,
    /// From `hello`.
    pub stream_id: StreamId,
    /// From `hello`.
    pub generation: Generation,
}

impl AuthTranscript {
    /// The MAC input for `role`:
    ///
    /// ```text
    /// lp(AUTH_TRANSCRIPT_DOMAIN) || lp(role label) || lp(token id)
    /// || u16be(node major) || u16be(node minor) || u16be(hub major) || u16be(hub minor)
    /// || lp(node nonce) || lp(hub nonce) || lp(node instance) || lp(hub instance)
    /// || lp(boot id) || lp(stream id) || u32be(generation)
    /// ```
    ///
    /// where `lp(x) = u32be(len(x)) || x`, strings are UTF-8, nonces are their 32 raw bytes
    /// and UUIDs their 16 raw bytes.
    pub fn message(&self, role: AuthRole) -> Vec<u8> {
        let mut out = Vec::with_capacity(256);
        push_lp(&mut out, AUTH_TRANSCRIPT_DOMAIN.as_bytes());
        push_lp(&mut out, role.label().as_bytes());
        push_lp(&mut out, self.token_id.0.as_bytes());
        for version in [self.node_version, self.hub_version] {
            out.extend_from_slice(&version.major.to_be_bytes());
            out.extend_from_slice(&version.minor.to_be_bytes());
        }
        push_lp(&mut out, self.node_nonce.as_bytes());
        push_lp(&mut out, self.hub_nonce.as_bytes());
        push_lp(&mut out, self.node_instance.as_bytes());
        push_lp(&mut out, self.hub_instance.as_bytes());
        push_lp(&mut out, self.boot_id.as_str().as_bytes());
        push_lp(&mut out, self.stream_id.as_bytes());
        out.extend_from_slice(&self.generation.get().to_be_bytes());
        out
    }

    /// Computes the proof for `role`.
    pub fn prove(&self, key: &NodeAuthKey, role: AuthRole) -> Result<AuthProof, AuthError> {
        let mut mac =
            Hmac::<Sha256>::new_from_slice(key.as_bytes()).map_err(|_| AuthError::KeyLength)?;
        mac.update(&self.message(role));
        Ok(AuthProof(mac.finalize().into_bytes().into()))
    }

    /// Checks a proof for `role` in constant time.
    pub fn verify(
        &self,
        key: &NodeAuthKey,
        role: AuthRole,
        proof: &AuthProof,
    ) -> Result<(), AuthError> {
        let mut mac =
            Hmac::<Sha256>::new_from_slice(key.as_bytes()).map_err(|_| AuthError::KeyLength)?;
        mac.update(&self.message(role));
        mac.verify_slice(proof.as_bytes())
            .map_err(|_| AuthError::BadProof)
    }
}

/// Appends `u32be(len(bytes)) || bytes`.
fn push_lp(out: &mut Vec<u8>, bytes: &[u8]) {
    // Every field is far below 4 GiB; saturate instead of panicking.
    let len = u32::try_from(bytes.len()).unwrap_or(u32::MAX);
    out.extend_from_slice(&len.to_be_bytes());
    out.extend_from_slice(bytes);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn token_round_trip_and_redaction() {
        let token = NodeToken::generate();
        let text = token.expose();
        let parsed: NodeToken = text.parse().unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(parsed, token);
        assert!(!format!("{token:?}").contains(&text[24..]));
        assert!("cnode1.abc.def".parse::<NodeToken>().is_err());
        assert!(format!("{:?}", token.auth_key()).contains("redacted"));
    }

    #[test]
    fn nonces_differ() {
        assert_ne!(Nonce::random(), Nonce::random());
    }
}
