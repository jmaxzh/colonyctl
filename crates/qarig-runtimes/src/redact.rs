//! Masking known secret values before data leaves the node (architecture §9.7).
//!
//! Two ways, for two kinds of data:
//!
//! - **Events** are masked by structure: the node turns every event into a JSON value and
//!   masks each string and object key in it ([`Redactor::redact_json`]) before it writes
//!   the outbox. This sees decoded text, so escaping does not hide a secret, and numbers
//!   and the structure stay intact.
//! - **Raw bytes** (the raw archive, files uploaded as blobs) are masked byte for byte
//!   ([`Redactor::redact`]). Each secret is also registered in its JSON-escaped form, so a
//!   secret containing `"`, `\` or control characters is found inside JSON text too. A
//!   short or numeric secret can make a masked JSON line invalid; see
//!   [`crate::archive`].

use std::borrow::Cow;
use std::sync::{Arc, PoisonError, RwLock};

/// Values shorter than this are not masked: they would garble ordinary text.
pub const MIN_SECRET_LEN: usize = 4;

/// The set of secret values known on the node, shared by everything that writes data
/// meant to leave it (the raw archive, steps, events).
///
/// Every occurrence of a secret is replaced by the same number of `*` bytes, so byte
/// lengths and offsets do not change and valid UTF-8 stays valid.
#[derive(Debug, Clone, Default)]
pub struct Redactor {
    secrets: Arc<RwLock<Vec<Vec<u8>>>>,
}

impl Redactor {
    /// Adds a secret value, its JSON-escaped form if that differs, and its UTF-16 forms (what
    /// some Windows programs write into their logs). Values shorter
    /// than [`MIN_SECRET_LEN`] bytes are ignored.
    pub fn add(&self, secret: &str) {
        if secret.len() < MIN_SECRET_LEN {
            return;
        }
        let escaped = serde_json::to_string(secret)
            .ok()
            .and_then(|quoted| {
                quoted
                    .strip_prefix('"')
                    .and_then(|q| q.strip_suffix('"'))
                    .map(str::to_owned)
            })
            .filter(|escaped| escaped != secret);
        let wide = |bytes: fn(u16) -> [u8; 2]| secret.encode_utf16().flat_map(bytes).collect();
        let forms = std::iter::once(secret.as_bytes().to_vec())
            .chain(escaped.map(String::into_bytes))
            .chain([wide(u16::to_le_bytes), wide(u16::to_be_bytes)]);
        let mut secrets = self.secrets.write().unwrap_or_else(PoisonError::into_inner);
        for form in forms {
            if !secrets.contains(&form) {
                secrets.push(form);
            }
        }
        // Longest first, so a secret that contains another is masked whole.
        secrets.sort_by_key(|s| std::cmp::Reverse(s.len()));
    }

    /// Whether no secrets are registered.
    pub fn is_empty(&self) -> bool {
        self.secrets
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .is_empty()
    }

    /// The length in bytes of the longest form of a secret.
    pub fn longest(&self) -> usize {
        self.secrets
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .first()
            .map_or(0, Vec::len)
    }

    /// `data` with every known secret masked.
    pub fn redact<'a>(&self, data: &'a [u8]) -> Cow<'a, [u8]> {
        let secrets = self.secrets.read().unwrap_or_else(PoisonError::into_inner);
        let mut out: Option<Vec<u8>> = None;
        for secret in secrets.iter() {
            let current = out.as_deref().unwrap_or(data);
            let mut i = 0;
            let mut found = Vec::new();
            while let Some(pos) = find(&current[i..], secret) {
                found.push(i + pos);
                i += pos + secret.len();
            }
            if !found.is_empty() {
                let buf = out.get_or_insert_with(|| data.to_vec());
                for start in found {
                    buf[start..start + secret.len()].fill(b'*');
                }
            }
        }
        match out {
            Some(buf) => Cow::Owned(buf),
            None => Cow::Borrowed(data),
        }
    }

    /// `text` with every known secret masked.
    pub fn redact_str<'a>(&self, text: &'a str) -> Cow<'a, str> {
        match self.redact(text.as_bytes()) {
            Cow::Borrowed(_) => Cow::Borrowed(text),
            // Masking replaces whole UTF-8 sequences with ASCII, so this cannot fail.
            Cow::Owned(bytes) => Cow::Owned(
                String::from_utf8(bytes)
                    .unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned()),
            ),
        }
    }
}

impl Redactor {
    /// Masks every known secret in every string and object key of `value`, recursively.
    /// Returns whether anything was masked. Numbers, booleans and the structure are not
    /// changed, so the value stays valid for its schema.
    pub fn redact_json(&self, value: &mut serde_json::Value) -> bool {
        if self.is_empty() {
            return false;
        }
        match value {
            serde_json::Value::String(text) => match self.redact_str(text) {
                Cow::Borrowed(_) => false,
                Cow::Owned(masked) => {
                    *text = masked;
                    true
                }
            },
            serde_json::Value::Array(items) => items
                .iter_mut()
                .fold(false, |changed, item| self.redact_json(item) | changed),
            serde_json::Value::Object(members) => {
                let mut changed = false;
                let old = std::mem::take(members);
                for (key, mut member) in old {
                    changed |= self.redact_json(&mut member);
                    let key = match self.redact_str(&key) {
                        Cow::Borrowed(_) => key,
                        Cow::Owned(masked) => {
                            changed = true;
                            masked
                        }
                    };
                    members.insert(key, member);
                }
                changed
            }
            _ => false,
        }
    }
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn masks_every_occurrence_with_same_length() {
        let redactor = Redactor::default();
        redactor.add("abc");
        redactor.add("tok-123");
        redactor.add("tok-123-long");
        let text = "tok-123 and tok-123-long and abc and tök";
        assert_eq!(
            redactor.redact_str(text),
            "******* and ************ and abc and tök"
        );
        assert!(matches!(redactor.redact_str("clean"), Cow::Borrowed(_)));
        redactor.add("ö-secret");
        assert_eq!(redactor.redact_str("xö-secrety"), "x*********y");
    }

    #[test]
    fn escaped_forms_are_masked_in_json_text() {
        let redactor = Redactor::default();
        redactor.add(r#"pa"ss\word"#);
        let line = serde_json::json!({ "token": r#"pa"ss\word"# }).to_string();
        assert!(!redactor.redact_str(&line).contains("ss"));
    }

    #[test]
    fn json_values_are_masked_by_structure() {
        let redactor = Redactor::default();
        redactor.add(r#"k"ey-1"#);
        redactor.add("12345");
        let mut value = serde_json::json!({
            "kind": "job_finished",
            "error": r#"failed with k"ey-1"#,
            "port": 12345,
            "headers": { r#"k"ey-1"#: "x" },
            "list": ["a k\"ey-1 b"]
        });
        assert!(redactor.redact_json(&mut value));
        let text = value.to_string();
        assert!(!text.contains("ey-1"), "{text}");
        // Numbers are not strings: they stay, and the value stays valid JSON.
        assert_eq!(value["port"], 12345);
        assert_eq!(value["kind"], "job_finished");
        assert!(serde_json::from_str::<serde_json::Value>(&text).is_ok());
    }
}
