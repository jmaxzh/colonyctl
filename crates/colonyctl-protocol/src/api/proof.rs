//! The hub's proof to API clients (`docs/api.md` §2, ADR 0024): before a client sends the
//! API token, it sends a fresh random challenge to the health endpoint, which needs no
//! credential, and checks the answer. Only a hub that holds the data directory's token
//! can compute it, so the token never goes to another program that took the API port
//! while the hub was down.
//!
//! `proof = HMAC-SHA256(key = the 32 bytes the token's 64 hexadecimal characters encode,
//! msg = HUB_PROOF_DOMAIN || 0x00 || the 32 challenge bytes)`, pinned by a test vector.

use std::borrow::Cow;
use std::fmt;
use std::str::FromStr;

use hmac::{Hmac, KeyInit, Mac};
use schemars::{JsonSchema, Schema, SchemaGenerator, json_schema};
use serde::{Deserialize, Deserializer, Serialize, Serializer, de};
use sha2::Sha256;

use crate::node::auth::{ParseAuthError, hex32};

/// The domain separation string of the hub's proof: the first part of the MAC input,
/// so the proof can be mistaken for no other use of the token.
pub const HUB_PROOF_DOMAIN: &str = "colonyctl api hub proof v1";

/// The query parameter of `GET /api/v1/health` that carries the challenge.
pub const HEALTH_CHALLENGE_PARAM: &str = "challenge";

hex32! {
    /// A client's challenge to the hub: 32 bytes from a CSPRNG, fresh for every request
    /// that carries the token, sent as 64 lowercase hexadecimal characters.
    HubChallenge, "hub challenge", redacted = false
}

hex32! {
    /// The hub's answer to a [`HubChallenge`] (see [`hub_proof`]).
    HubProof, "hub proof", redacted = false
}

impl HubChallenge {
    /// A fresh challenge from the operating system's CSPRNG.
    pub fn random() -> Self {
        let mut bytes = [0u8; 32];
        rand::fill(&mut bytes[..]);
        Self(bytes)
    }
}

/// The hub's proof for `challenge` under the API token `api_token` (64 hexadecimal
/// characters, as in the `api-token` file; surrounding whitespace is ignored). Fails when
/// the token is not 64 hexadecimal characters.
pub fn hub_proof(api_token: &str, challenge: &HubChallenge) -> Result<HubProof, ParseAuthError> {
    let mut key = [0u8; 32];
    hex::decode_to_slice(api_token.trim(), &mut key).map_err(|_| ParseAuthError("API token"))?;
    let mut mac = Hmac::<Sha256>::new_from_slice(&key).map_err(|_| ParseAuthError("API token"))?;
    mac.update(HUB_PROOF_DOMAIN.as_bytes());
    mac.update(&[0u8]);
    mac.update(challenge.as_bytes());
    Ok(HubProof(mac.finalize().into_bytes().into()))
}

impl HubProof {
    /// Whether this is the proof for `challenge` under `api_token`, compared in constant
    /// time. `false` when the token is malformed.
    pub fn verify(&self, api_token: &str, challenge: &HubChallenge) -> bool {
        use subtle::ConstantTimeEq;
        hub_proof(api_token, challenge).is_ok_and(|expected| expected.0.ct_eq(&self.0).into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TOKEN: &str = "000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f";

    #[test]
    fn only_the_right_proof_verifies() {
        let challenge = HubChallenge::random();
        let proof = hub_proof(TOKEN, &challenge).unwrap_or_else(|e| panic!("{e}"));
        assert!(proof.verify(TOKEN, &challenge));
        assert!(proof.verify(&format!(" {}\n", TOKEN.to_ascii_uppercase()), &challenge));
        assert!(!proof.verify(TOKEN, &HubChallenge::random()));
        assert!(!proof.verify(&"1".repeat(64), &challenge));
        assert!(!proof.verify("short", &challenge));
        assert!(hub_proof("zz", &challenge).is_err());
    }

    #[test]
    fn challenges_are_64_lowercase_hex_characters() {
        let challenge = HubChallenge::random();
        assert_eq!(challenge.to_hex().parse::<HubChallenge>(), Ok(challenge));
        assert_ne!(HubChallenge::random(), challenge);
        for bad in ["", "00", &"A".repeat(64), &"g".repeat(64), &"0".repeat(65)] {
            assert!(bad.parse::<HubChallenge>().is_err(), "{bad:?}");
        }
    }
}
