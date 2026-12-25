//! SHA-256 digests used for content addressing, and the canonical JSON form that
//! content hashes of JSON values are computed over.

use std::borrow::Cow;
use std::fmt;
use std::str::FromStr;

use schemars::{JsonSchema, Schema, SchemaGenerator, json_schema};
use serde::{Deserialize, Deserializer, Serialize, Serializer, de};
use sha2::{Digest, Sha256};

/// A SHA-256 digest, serialised as 64 lowercase hexadecimal characters.
///
/// Identifies blobs (skill bundles, raw output archives, transcripts) and agent
/// definition snapshots.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Sha256Digest([u8; 32]);

/// The text is not a 64-character lowercase hexadecimal SHA-256 digest.
#[derive(Debug, thiserror::Error)]
#[error("invalid SHA-256 digest: expected 64 lowercase hexadecimal characters")]
pub struct ParseDigestError;

impl Sha256Digest {
    /// Wraps raw digest bytes.
    pub const fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    /// Hashes `data`.
    pub fn of(data: impl AsRef<[u8]>) -> Self {
        Self(Sha256::digest(data.as_ref()).into())
    }

    /// The raw digest bytes.
    pub const fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }

    /// The digest as 64 lowercase hexadecimal characters.
    pub fn to_hex(&self) -> String {
        hex::encode(self.0)
    }

    /// Hashes a JSON value under a domain: `SHA-256(domain || 0x00 || canonical(value))`,
    /// with [`canonical_json`]. Used for definition snapshots and dispatch idempotency.
    pub fn of_json(domain: &str, value: &serde_json::Value) -> Self {
        let mut hasher = Sha256::new();
        hasher.update(domain.as_bytes());
        hasher.update([0u8]);
        hasher.update(canonical_json(value));
        Self(hasher.finalize().into())
    }
}

/// The canonical JSON form of a value, which content hashes are computed over
/// (`docs/protocol.md`, "Canonical JSON"):
///
/// - no whitespace;
/// - object members sorted by the UTF-8 bytes of their keys;
/// - object members whose value is `null`, `[]` or `{}` left out (recursively, after
///   their own members were left out), so that adding an optional field in a later
///   version does not change the hash of values that do not use it;
/// - array elements kept as they are, in order;
/// - strings and numbers written as `serde_json` writes them (only `"`, `\` and control
///   characters escaped; non-ASCII text as UTF-8).
pub fn canonical_json(value: &serde_json::Value) -> Vec<u8> {
    let mut out = Vec::new();
    write_canonical(value, &mut out);
    out
}

fn is_omitted(value: &serde_json::Value) -> bool {
    match value {
        serde_json::Value::Null => true,
        serde_json::Value::Array(items) => items.is_empty(),
        serde_json::Value::Object(members) => members.values().all(is_omitted),
        _ => false,
    }
}

fn write_canonical(value: &serde_json::Value, out: &mut Vec<u8>) {
    match value {
        serde_json::Value::Array(items) => {
            out.push(b'[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(b',');
                }
                write_canonical(item, out);
            }
            out.push(b']');
        }
        serde_json::Value::Object(members) => {
            let mut entries: Vec<(&String, &serde_json::Value)> = members
                .iter()
                .filter(|(_, member)| !is_omitted(member))
                .collect();
            entries.sort_by(|a, b| a.0.as_bytes().cmp(b.0.as_bytes()));
            out.push(b'{');
            for (i, (key, member)) in entries.into_iter().enumerate() {
                if i > 0 {
                    out.push(b',');
                }
                write_scalar(&serde_json::Value::String(key.clone()), out);
                out.push(b':');
                write_canonical(member, out);
            }
            out.push(b'}');
        }
        scalar => write_scalar(scalar, out),
    }
}

fn write_scalar(value: &serde_json::Value, out: &mut Vec<u8>) {
    // Writing a scalar JSON value into a Vec cannot fail.
    let _ = serde_json::to_writer(&mut *out, value);
}

impl fmt::Debug for Sha256Digest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Sha256Digest({})", self.to_hex())
    }
}

impl fmt::Display for Sha256Digest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_hex())
    }
}

impl FromStr for Sha256Digest {
    type Err = ParseDigestError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        if s.len() != 64 || s.bytes().any(|b| b.is_ascii_uppercase()) {
            return Err(ParseDigestError);
        }
        let mut bytes = [0u8; 32];
        hex::decode_to_slice(s, &mut bytes).map_err(|_| ParseDigestError)?;
        Ok(Self(bytes))
    }
}

impl Serialize for Sha256Digest {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.to_hex())
    }
}

impl<'de> Deserialize<'de> for Sha256Digest {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = Cow::<'de, str>::deserialize(deserializer)?;
        text.parse().map_err(de::Error::custom)
    }
}

impl JsonSchema for Sha256Digest {
    fn schema_name() -> Cow<'static, str> {
        "Sha256Digest".into()
    }

    fn json_schema(_: &mut SchemaGenerator) -> Schema {
        json_schema!({
            "description": "A SHA-256 digest as 64 lowercase hexadecimal characters.",
            "type": "string",
            "pattern": "^[0-9a-f]{64}$"
        })
    }
}

impl ts_rs::TS for Sha256Digest {
    type WithoutGenerics = Self;
    type OptionInnerType = Self;

    fn name(_: &ts_rs::Config) -> String {
        "string".to_owned()
    }

    fn inline(cfg: &ts_rs::Config) -> String {
        Self::name(cfg)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hashes_and_parses() {
        let digest = Sha256Digest::of(b"abc");
        let hex = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
        assert_eq!(digest.to_hex(), hex);
        assert_eq!(hex.parse::<Sha256Digest>().ok(), Some(digest));
        assert!(hex.to_uppercase().parse::<Sha256Digest>().is_err());
        assert!("abc".parse::<Sha256Digest>().is_err());
    }

    #[test]
    fn canonical_json_sorts_and_omits_empty_members() {
        let value = serde_json::json!({
            "b": 1,
            "a": {"z": null, "y": [], "x": {}},
            "c": [null, {"k": "v\"é"}],
            "d": null
        });
        assert_eq!(
            String::from_utf8(canonical_json(&value)).unwrap_or_default(),
            r#"{"b":1,"c":[null,{"k":"v\"é"}]}"#
        );
        let with_new_optional = serde_json::json!({"b": 1, "c": [null, {"k": "v\"é"}], "e": null});
        assert_eq!(
            Sha256Digest::of_json("d", &value),
            Sha256Digest::of_json("d", &with_new_optional)
        );
        assert_ne!(
            Sha256Digest::of_json("d", &value),
            Sha256Digest::of_json("other", &value)
        );
    }
}
