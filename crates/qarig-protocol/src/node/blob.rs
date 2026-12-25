//! The content-addressed, resumable blob endpoint for large payloads (skill bundles, raw
//! output archives, transcripts). Served over HTTP on the node port next to the WebSocket;
//! the message stream carries [`BlobRef`]s only.
//!
//! | Method | Path | Purpose |
//! |---|---|---|
//! | `GET` | `/v1/blobs/{sha256}/status` | [`BlobStatus`]: how much the hub has |
//! | `PUT` | `/v1/blobs/{sha256}?job=J&attempt=A&leaseEpoch=E&offset=N&size=S` | append a chunk ([`BlobUploadQuery`]); answers [`BlobStatus`] |
//! | `GET` | `/v1/blobs/{sha256}` | download (supports `Range`) |
//!
//! Requests carry `Authorization: Bearer <blobToken>` from `welcome`, which binds them to
//! one node. Uploads name the attempt they belong to, so the hub can check that the
//! attempt is assigned to that node and count bytes per job and per node. Partial
//! uploads are kept per node until their digest is verified. Errors use [`BlobError`].
//! See `docs/protocol.md` §9 for the full rules.

use std::borrow::Cow;

use schemars::{JsonSchema, Schema, SchemaGenerator};
use serde::{Deserialize, Serialize};

use super::events::ArtifactKind;
use crate::Sha256Digest;
use crate::ids::{AttemptNo, JobId, LeaseEpoch};

/// The path prefix of the blob endpoint on the node port.
pub const BLOBS_PATH: &str = "/v1/blobs";

/// A reference to a blob.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct BlobRef {
    /// SHA-256 of the content.
    pub sha256: Sha256Digest,
    /// Size in bytes.
    pub size: u64,
    /// The media type, if known (for example `application/x-ndjson`).
    pub media_type: Option<String>,
}

/// How much of a blob the hub holds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct BlobStatus {
    /// The blob.
    pub sha256: Sha256Digest,
    /// Missing, partial or complete.
    pub state: BlobState,
    /// Bytes received so far; the next upload must start at this offset.
    pub received: u64,
    /// The declared total size, once an upload has started.
    pub size: Option<u64>,
}

/// Upload state of a blob.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum BlobState {
    /// Nothing received.
    Missing,
    /// Some bytes received.
    Partial,
    /// All bytes received and the digest verified.
    Complete,
}

/// Query parameters of a chunk upload.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct BlobUploadQuery {
    /// The job the blob belongs to.
    pub job: JobId,
    /// The attempt.
    pub attempt: AttemptNo,
    /// The attempt's lease epoch; it must be assigned to the uploading node.
    pub lease_epoch: LeaseEpoch,
    /// What the blob will be reported as, if known.
    #[serde(default)]
    pub kind: Option<ArtifactKind>,
    /// Where the chunk starts; must equal the hub's `received`.
    pub offset: u64,
    /// The blob's total size; must be the same for every chunk.
    pub size: u64,
}

/// An error from the blob endpoint.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct BlobError {
    /// What went wrong.
    pub code: BlobErrorCode,
    /// A human-readable explanation.
    pub message: String,
    /// The current state, when it helps the client resume.
    pub status: Option<BlobStatus>,
}

/// Error codes of the blob endpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum BlobErrorCode {
    /// Missing or invalid bearer token, or an attempt not assigned to this node (HTTP
    /// 401).
    Unauthorized,
    /// `offset` is not the hub's `received` (HTTP 409); resume from `status.received`.
    OffsetMismatch,
    /// `size` differs from an earlier chunk (HTTP 409).
    SizeMismatch,
    /// The blob or the chunk exceeds the limits, or the job's or node's byte budget is
    /// used up (HTTP 413).
    TooLarge,
    /// All bytes arrived but their digest differs (HTTP 422); the partial blob is
    /// discarded.
    DigestMismatch,
    /// The blob does not exist (HTTP 404, downloads only).
    NotFound,
    /// The hub had the blob and removed its file (HTTP 410, downloads only); it can be
    /// uploaded again.
    Expired,
    /// The chunk did not arrive in time (HTTP 503); retry from the current status.
    Timeout,
    /// A code of a later version. Only received, never sent; clients rely on the HTTP
    /// status.
    #[serde(other)]
    Unknown,
}

impl JsonSchema for BlobErrorCode {
    fn schema_name() -> Cow<'static, str> {
        "BlobErrorCode".into()
    }

    fn json_schema(_: &mut SchemaGenerator) -> Schema {
        super::open_enum_schema(
            "Error codes of the blob endpoint. Clients treat codes they do not know as unknown and rely on the HTTP status.",
            &[
                "unauthorized",
                "offset_mismatch",
                "size_mismatch",
                "too_large",
                "digest_mismatch",
                "not_found",
                "expired",
            ],
        )
    }
}
