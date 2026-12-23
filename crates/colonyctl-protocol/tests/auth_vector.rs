//! The authentication transcript test vector published in `docs/protocol.md`, and the
//! API's hub proof vector published in `docs/api.md` §2. The expected values were computed
//! with an independent implementation (Python `hmac`).

use colonyctl_protocol::api::{HUB_PROOF_DOMAIN, HubChallenge, HubProof, hub_proof};
use colonyctl_protocol::ids::{BootId, Generation, InstanceId, StreamId};
use colonyctl_protocol::node::ProtocolVersion;
use colonyctl_protocol::node::auth::{
    AuthError, AuthProof, AuthRole, AuthTranscript, NodeAuthKey, NodeToken, Nonce, TokenId,
};

const TOKEN: &str =
    "cnode1.0123456789abcdef.000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f";
const KEY: &str = "4565d450ec7346a8ef705c778d99d63b1adc629d9fe702b7b9be0b7a52e0e340";
const HUB_MESSAGE: &str = "00000016636f6c6f6e7963746c206e6f646520617574682076310000000368756200000010303132333435363738396162636465660001000000010000000000201111111111111111111111111111111111111111111111111111111111111111000000202222222222222222222222222222222222222222222222222222222222222222000000100000000000004000800000000000000100000010000000000000400080000000000000020000002437663363326131302d356239652d346432312d396334652d326131623363346435653666000000100000000000004000800000000000000300000007";
const HUB_PROOF: &str = "11cf50eaa92c7cb6bc618990c5edd6ffbdd6a8c6a457eff4c6ac2c2a5584cccc";
const NODE_PROOF: &str = "604a87e047cd01f095eef5721b6af092da1716a566d27dea1be7360cd8f1ef76";

fn parse<T: std::str::FromStr>(text: &str) -> T
where
    T::Err: std::fmt::Debug,
{
    text.parse()
        .unwrap_or_else(|e| panic!("cannot parse {text}: {e:?}"))
}

fn transcript() -> AuthTranscript {
    AuthTranscript {
        token_id: TokenId::new("0123456789abcdef"),
        node_version: ProtocolVersion::new(1, 0),
        hub_version: ProtocolVersion::new(1, 0),
        node_nonce: Nonce::from_bytes([0x11; 32]),
        hub_nonce: Nonce::from_bytes([0x22; 32]),
        node_instance: parse::<InstanceId>("00000000-0000-4000-8000-000000000001"),
        hub_instance: parse::<InstanceId>("00000000-0000-4000-8000-000000000002"),
        boot_id: BootId::new("7f3c2a10-5b9e-4d21-9c4e-2a1b3c4d5e6f"),
        stream_id: parse::<StreamId>("00000000-0000-4000-8000-000000000003"),
        generation: Generation::new(7),
    }
}

#[test]
fn key_derivation_matches_vector() {
    let token: NodeToken = parse(TOKEN);
    assert_eq!(token.auth_key().to_hex(), KEY);
    assert_eq!(token.expose(), TOKEN);
}

#[test]
fn transcript_bytes_match_vector() {
    let message = transcript().message(AuthRole::Hub);
    assert_eq!(hex::encode(message), HUB_MESSAGE);
}

#[test]
fn proofs_match_vector_and_verify() -> Result<(), AuthError> {
    let key: NodeAuthKey = parse(KEY);
    let t = transcript();
    let hub = t.prove(&key, AuthRole::Hub)?;
    let node = t.prove(&key, AuthRole::Node)?;
    assert_eq!(hub.to_hex(), HUB_PROOF);
    assert_eq!(node.to_hex(), NODE_PROOF);
    t.verify(&key, AuthRole::Hub, &hub)?;
    t.verify(&key, AuthRole::Node, &node)?;
    Ok(())
}

#[test]
fn proofs_cannot_be_reflected_or_replayed() -> Result<(), AuthError> {
    let key: NodeAuthKey = parse(KEY);
    let t = transcript();
    let hub = t.prove(&key, AuthRole::Hub)?;
    // Reflection: the hub's proof is not a valid node proof.
    assert_eq!(
        t.verify(&key, AuthRole::Node, &hub),
        Err(AuthError::BadProof)
    );
    // Replay: a proof for one hub nonce does not verify under another.
    let fresh = AuthTranscript {
        hub_nonce: Nonce::from_bytes([0x23; 32]),
        ..t.clone()
    };
    let node = t.prove(&key, AuthRole::Node)?;
    assert_eq!(
        fresh.verify(&key, AuthRole::Node, &node),
        Err(AuthError::BadProof)
    );
    // Wrong key.
    let other = NodeToken::generate().auth_key();
    assert_eq!(
        t.verify(&other, AuthRole::Node, &node),
        Err(AuthError::BadProof)
    );
    // Any changed bound field.
    let moved = AuthTranscript {
        generation: Generation::new(8),
        ..t
    };
    assert_eq!(
        moved.verify(&key, AuthRole::Node, &node),
        Err(AuthError::BadProof)
    );
    Ok(())
}

#[test]
fn proofs_serialise_as_hex() {
    let proof: AuthProof = parse(HUB_PROOF);
    assert_eq!(
        serde_json::to_string(&proof).unwrap_or_default(),
        format!("\"{HUB_PROOF}\"")
    );
}

/// `docs/api.md` §2: the API token, the challenge and the proof the hub answers with.
const API_TOKEN: &str = "000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f";
const API_CHALLENGE: &str = "4242424242424242424242424242424242424242424242424242424242424242";
const API_HUB_PROOF: &str = "8478c58208046950ede3ca75bc54a28c350fc311f934b92387852ed083a1636f";

#[test]
fn the_api_hub_proof_matches_vector() {
    assert_eq!(HUB_PROOF_DOMAIN, "colonyctl api hub proof v1");
    let challenge: HubChallenge = parse(API_CHALLENGE);
    assert_eq!(challenge, HubChallenge::from_bytes([0x42; 32]));
    let proof = hub_proof(API_TOKEN, &challenge).unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(proof.to_hex(), API_HUB_PROOF);
    assert!(parse::<HubProof>(API_HUB_PROOF).verify(API_TOKEN, &challenge));
    assert_eq!(
        serde_json::to_value(proof).unwrap_or_default(),
        serde_json::json!(API_HUB_PROOF)
    );
}
