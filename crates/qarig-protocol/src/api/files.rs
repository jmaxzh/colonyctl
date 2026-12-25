//! Sending files to the hub before a dispatch names them (`docs/api.md` §3.7).

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// The largest body of one `PUT /api/v1/uploads/{sha256}`.
pub const MAX_UPLOAD_CHUNK_BYTES: u64 = 8 * 1024 * 1024;

/// How long the hub keeps an uploaded file no job was dispatched with, in hours.
pub const UNUSED_UPLOAD_HOURS: u32 = 24;

/// The query of `PUT /api/v1/uploads/{sha256}`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct UploadQuery {
    /// Where the chunk starts; must be the hub's `received`.
    pub offset: u64,
    /// The size of the whole file, the same for every chunk.
    pub size: u64,
}

/// How much of a file the hub has.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct UploadStatus {
    /// Whether it has all of it, with the digest checked. Jobs can be dispatched with it then.
    pub complete: bool,
    /// The bytes received; the next chunk starts there.
    pub received: u64,
}
