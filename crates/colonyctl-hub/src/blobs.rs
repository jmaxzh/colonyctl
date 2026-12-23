//! The blob endpoint on the node port (protocol §9) and the hub's blob store.
//!
//! Complete blobs live in `blobs/<sha256>`; partial uploads in
//! `blobs/partial/<node key>-<sha256>`, one per node, so one node's partial upload never
//! affects another's. Requests carry the connection's `blobToken`; uploads name the
//! attempt they belong to, which must be assigned to the uploading node, and count
//! against the job's and the node's byte budgets.

use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::body::Body;
use axum::extract::{Path as UrlPath, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use colonyctl_protocol::Sha256Digest;
use colonyctl_protocol::node::auth::BlobToken;
use colonyctl_protocol::node::blob::{
    BlobError, BlobErrorCode, BlobState, BlobStatus, BlobUploadQuery,
};
use colonyctl_protocol::node::limits::{MAX_BLOB_BYTES, MAX_BLOB_CHUNK_BYTES};
use futures_util::StreamExt;
use rusqlite::{Connection, OptionalExtension, params};
use sha2::{Digest, Sha256};

use crate::core::{Core, Fail};
use crate::layout::BLOBS_DIR_NAME;
use crate::util::{i64_of, now_ms, u64_of};

/// The most blob bytes one job may upload (all its attempts).
pub(crate) const MAX_BLOB_BYTES_PER_JOB: u64 = 16 * 1024 * 1024 * 1024;

/// The most blob bytes one node may have uploaded or in progress.
pub(crate) const MAX_BLOB_BYTES_PER_NODE: u64 = 64 * 1024 * 1024 * 1024;

/// How long an abandoned partial upload is kept, in milliseconds.
const PARTIAL_UPLOAD_TTL_MS: i64 = 24 * 3600 * 1000;

/// The free space the hub keeps on its data directory's disk: uploads that would leave
/// less (counting what unfinished uploads still have to send) are refused, so that the
/// database can always be written.
pub(crate) const MIN_FREE_DISK_BYTES: u64 = 1024 * 1024 * 1024;

/// Whether `incoming` more bytes, plus what unfinished uploads still have to send
/// (`pending`), would leave the disk under [`MIN_FREE_DISK_BYTES`]. A disk whose free
/// space cannot be read is not held against the upload.
fn disk_too_full(core: &Core, pending: u64, incoming: u64) -> bool {
    colonyctl_platform::free_disk_bytes(&core.data_dir)
        .is_ok_and(|free| leaves_too_little(free, pending, incoming))
}

fn leaves_too_little(free: u64, pending: u64, incoming: u64) -> bool {
    free.saturating_sub(pending.saturating_add(incoming)) < MIN_FREE_DISK_BYTES
}

/// How long one chunk (at most 8 MiB) may take to arrive: 64 KiB/s at least.
const CHUNK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(128);

/// The lock of one blob of one node, held while its upload is checked and written.
async fn blob_lock(
    core: &Core,
    node: &str,
    sha: &Sha256Digest,
) -> tokio::sync::OwnedMutexGuard<()> {
    let lock = {
        let mut locks = core
            .blob_locks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // Locks nobody holds or waits for are dropped.
        locks.retain(|_, lock| std::sync::Arc::strong_count(lock) > 1);
        std::sync::Arc::clone(
            locks
                .entry((node.to_owned(), sha.to_hex()))
                .or_insert_with(|| std::sync::Arc::new(tokio::sync::Mutex::new(()))),
        )
    };
    lock.lock_owned().await
}

const PARTIAL_DIR: &str = "partial";

/// The directory of complete blobs.
pub(crate) fn blobs_dir(data_dir: &Path) -> PathBuf {
    data_dir.join(BLOBS_DIR_NAME)
}

fn blob_path(data_dir: &Path, sha: &Sha256Digest) -> PathBuf {
    blobs_dir(data_dir).join(sha.to_hex())
}

fn partial_path(data_dir: &Path, node: &str, sha: &Sha256Digest) -> PathBuf {
    let key = hex::encode(&Sha256::digest(node.as_bytes())[..8]);
    blobs_dir(data_dir)
        .join(PARTIAL_DIR)
        .join(format!("{key}-{}", sha.to_hex()))
}

/// Stores a blob the hub made itself (a skill bundle) if it is not stored yet.
pub(crate) fn store_own(
    data_dir: &Path,
    conn: &Connection,
    sha: &Sha256Digest,
    bytes: &[u8],
) -> Result<(), Fail> {
    let path = blob_path(data_dir, sha);
    if !path.exists() {
        let dir = blobs_dir(data_dir);
        std::fs::create_dir_all(&dir)
            .map_err(|e| Fail::Other(format!("{}: {e}", dir.display())))?;
        let temp = dir.join(format!(".{}.tmp", sha.to_hex()));
        std::fs::write(&temp, bytes)
            .map_err(|e| Fail::Other(format!("{}: {e}", temp.display())))?;
        std::fs::rename(&temp, &path)
            .map_err(|e| Fail::Other(format!("{}: {e}", path.display())))?;
    }
    conn.execute(
        "INSERT INTO blobs (sha256, size, created_at_ms) VALUES (?1, ?2, ?3) ON CONFLICT (sha256) DO NOTHING",
        params![sha.to_hex(), i64_of(bytes.len() as u64), now_ms()],
    )?;
    Ok(())
}

fn error(
    status: StatusCode,
    code: BlobErrorCode,
    message: impl Into<String>,
    current: Option<BlobStatus>,
) -> Response {
    (
        status,
        axum::Json(BlobError {
            code,
            message: message.into(),
            status: current,
        }),
    )
        .into_response()
}

fn unauthorized(message: &str) -> Response {
    error(
        StatusCode::UNAUTHORIZED,
        BlobErrorCode::Unauthorized,
        message,
        None,
    )
}

fn internal(e: impl std::fmt::Display) -> Response {
    tracing::warn!(error = %e, "blob endpoint failed");
    (StatusCode::INTERNAL_SERVER_ERROR, "internal error").into_response()
}

/// The node whose connection's blob token the request carries.
fn authorised_node(core: &Core, headers: &HeaderMap) -> Option<String> {
    let token: BlobToken = headers
        .get(header::AUTHORIZATION)?
        .to_str()
        .ok()?
        .strip_prefix("Bearer ")?
        .trim()
        .parse()
        .ok()?;
    let live = core.live();
    live.iter()
        .find(|(_, n)| n.conn.as_ref().is_some_and(|c| c.blob_token.ct_eq(&token)))
        .map(|(name, _)| name.clone())
}

fn current_status(conn: &Connection, node: &str, sha: &Sha256Digest) -> Result<BlobStatus, Fail> {
    let complete: Option<i64> = conn
        .query_row(
            "SELECT size FROM blobs WHERE sha256 = ?1",
            [sha.to_hex()],
            |r| r.get(0),
        )
        .optional()?;
    if let Some(size) = complete {
        return Ok(BlobStatus {
            sha256: *sha,
            state: BlobState::Complete,
            received: u64_of(size),
            size: Some(u64_of(size)),
        });
    }
    let partial: Option<(i64, i64)> = conn
        .query_row(
            "SELECT received, size FROM blob_uploads WHERE node = ?1 AND sha256 = ?2",
            params![node, sha.to_hex()],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    Ok(match partial {
        Some((received, size)) => BlobStatus {
            sha256: *sha,
            state: BlobState::Partial,
            received: u64_of(received),
            size: Some(u64_of(size)),
        },
        None => BlobStatus {
            sha256: *sha,
            state: BlobState::Missing,
            received: 0,
            size: None,
        },
    })
}

/// `GET /v1/blobs/{sha256}/status`.
pub(crate) async fn status(
    State(core): State<Arc<Core>>,
    UrlPath(sha): UrlPath<String>,
    headers: HeaderMap,
) -> Response {
    let Some(node) = authorised_node(&core, &headers) else {
        return unauthorized("missing or invalid blob token");
    };
    let Ok(sha) = sha.parse::<Sha256Digest>() else {
        return error(
            StatusCode::NOT_FOUND,
            BlobErrorCode::NotFound,
            "not a SHA-256 digest",
            None,
        );
    };
    match core.read(|conn| current_status(conn, &node, &sha)) {
        Ok(status) => axum::Json(status).into_response(),
        Err(e) => internal(e),
    }
}

/// `PUT /v1/blobs/{sha256}?job=J&attempt=A&leaseEpoch=E&offset=N&size=S`.
pub(crate) async fn upload(
    State(core): State<Arc<Core>>,
    UrlPath(sha): UrlPath<String>,
    uri: Uri,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let Some(node) = authorised_node(&core, &headers) else {
        return unauthorized("missing or invalid blob token");
    };
    let Ok(sha) = sha.parse::<Sha256Digest>() else {
        return error(
            StatusCode::NOT_FOUND,
            BlobErrorCode::NotFound,
            "not a SHA-256 digest",
            None,
        );
    };
    let Ok(Query(query)) = Query::<BlobUploadQuery>::try_from_uri(&uri) else {
        return unauthorized(
            "an upload must name its attempt (job, attempt, leaseEpoch) and offset and size",
        );
    };
    if query.size > MAX_BLOB_BYTES {
        return error(
            StatusCode::PAYLOAD_TOO_LARGE,
            BlobErrorCode::TooLarge,
            format!("blobs are limited to {MAX_BLOB_BYTES} bytes"),
            None,
        );
    }
    let _serial = blob_lock(&core, &node, &sha).await;
    let data_dir = core.data_dir.clone();
    // Check ownership, state and budgets before reading the body.
    let checked = core.write(|tx, _| {
        let owner: Option<(String, i64)> = tx
            .query_row(
                "SELECT node, lease_epoch FROM attempts WHERE job = ?1 AND attempt = ?2",
                params![i64_of(query.job.get()), query.attempt.get()],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        if owner.as_ref().is_none_or(|(n, e)| *n != node || u64_of(*e) != query.lease_epoch.get()) {
            return Ok(Err(unauthorized("the attempt is not assigned to this node")));
        }
        let current = current_status(tx, &node, &sha)?;
        match current.state {
            BlobState::Complete => return Ok(Err(axum::Json(current).into_response())),
            BlobState::Partial => {
                if current.size != Some(query.size) {
                    return Ok(Err(error(StatusCode::CONFLICT, BlobErrorCode::SizeMismatch, "size differs from earlier chunks", Some(current))));
                }
                if current.received != query.offset {
                    return Ok(Err(error(StatusCode::CONFLICT, BlobErrorCode::OffsetMismatch, "offset is not the received byte count", Some(current))));
                }
            }
            BlobState::Missing => {
                if query.offset != 0 {
                    return Ok(Err(error(StatusCode::CONFLICT, BlobErrorCode::OffsetMismatch, "offset is not the received byte count", Some(current))));
                }
                let (job_bytes, node_bytes): (i64, i64) = tx.query_row(
                    "SELECT (SELECT coalesce(sum(size), 0) FROM blobs WHERE job = ?1)
                          + (SELECT coalesce(sum(size), 0) FROM blob_uploads WHERE job = ?1),
                            (SELECT coalesce(sum(size), 0) FROM blobs WHERE node = ?2)
                          + (SELECT coalesce(sum(size), 0) FROM blob_uploads WHERE node = ?2)",
                    params![i64_of(query.job.get()), node],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )?;
                if u64_of(job_bytes) + query.size > MAX_BLOB_BYTES_PER_JOB
                    || u64_of(node_bytes) + query.size > MAX_BLOB_BYTES_PER_NODE
                {
                    return Ok(Err(error(StatusCode::PAYLOAD_TOO_LARGE, BlobErrorCode::TooLarge, "the job's or the node's blob budget is used up", Some(current))));
                }
                let pending: i64 = tx.query_row(
                    "SELECT coalesce(sum(size - received), 0) FROM blob_uploads",
                    [],
                    |r| r.get(0),
                )?;
                if disk_too_full(&core, u64_of(pending), query.size) {
                    return Ok(Err(error(StatusCode::PAYLOAD_TOO_LARGE, BlobErrorCode::TooLarge, "the hub's disk is almost full", Some(current))));
                }
                let now = now_ms();
                tx.execute(
                    "INSERT INTO blob_uploads (node, sha256, job, attempt, lease_epoch, size, received, created_at_ms, updated_at_ms)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, 0, ?7, ?7)",
                    params![node, sha.to_hex(), i64_of(query.job.get()), query.attempt.get(), i64_of(query.lease_epoch.get()), i64_of(query.size), now],
                )?;
            }
        }
        Ok(Ok(()))
    });
    match checked {
        Ok(Ok(())) => {}
        Ok(Err(response)) => return response,
        Err(e) => return internal(e),
    }
    let limit = usize::try_from(MAX_BLOB_CHUNK_BYTES).unwrap_or(usize::MAX);
    let bytes = match tokio::time::timeout(CHUNK_TIMEOUT, axum::body::to_bytes(body, limit)).await {
        Ok(Ok(bytes)) => bytes,
        Ok(Err(_)) => {
            return error(
                StatusCode::PAYLOAD_TOO_LARGE,
                BlobErrorCode::TooLarge,
                format!("chunks are limited to {MAX_BLOB_CHUNK_BYTES} bytes"),
                None,
            );
        }
        // A stalled sender (a half-open tunnel) gives the blob up for its retries.
        Err(_) => {
            return error(
                StatusCode::SERVICE_UNAVAILABLE,
                BlobErrorCode::Timeout,
                format!(
                    "the chunk did not arrive within {} s",
                    CHUNK_TIMEOUT.as_secs()
                ),
                None,
            );
        }
    };
    let end = query.offset + bytes.len() as u64;
    if end > query.size {
        return error(
            StatusCode::PAYLOAD_TOO_LARGE,
            BlobErrorCode::TooLarge,
            "the chunk goes beyond the declared size",
            None,
        );
    }
    let partial = partial_path(&data_dir, &node, &sha);
    let offset = query.offset;
    let complete = end == query.size;
    let written = tokio::task::spawn_blocking(move || -> std::io::Result<Option<Sha256Digest>> {
        if let Some(dir) = partial.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&partial)?;
        file.set_len(offset)?;
        file.seek(SeekFrom::Start(offset))?;
        file.write_all(&bytes)?;
        file.sync_all()?;
        if !complete {
            return Ok(None);
        }
        file.seek(SeekFrom::Start(0))?;
        let mut hasher = Sha256::new();
        let mut buffer = vec![0u8; 1024 * 1024];
        loop {
            let n = file.read(&mut buffer)?;
            if n == 0 {
                break;
            }
            hasher.update(&buffer[..n]);
        }
        Ok(Some(Sha256Digest::from_bytes(hasher.finalize().into())))
    })
    .await;
    let digest = match written {
        Ok(Ok(digest)) => digest,
        Ok(Err(e)) => return internal(e),
        Err(e) => return internal(e),
    };
    let partial = partial_path(&data_dir, &node, &sha);
    let result = core.write(|tx, _| {
        let now = now_ms();
        match digest {
            None => {
                tx.execute(
                    "UPDATE blob_uploads SET received = ?3, updated_at_ms = ?4 WHERE node = ?1 AND sha256 = ?2",
                    params![node, sha.to_hex(), i64_of(end), now],
                )?;
                Ok(Ok(current_status(tx, &node, &sha)?))
            }
            Some(actual) if actual != sha => {
                tx.execute(
                    "DELETE FROM blob_uploads WHERE node = ?1 AND sha256 = ?2",
                    params![node, sha.to_hex()],
                )?;
                let _ = std::fs::remove_file(&partial);
                Ok(Err(()))
            }
            Some(_) => {
                let target = blob_path(&data_dir, &sha);
                if target.exists() {
                    let _ = std::fs::remove_file(&partial);
                } else {
                    std::fs::rename(&partial, &target)
                        .map_err(|e| Fail::Other(format!("{}: {e}", target.display())))?;
                }
                tx.execute(
                    "INSERT INTO blobs (sha256, size, node, job, attempt, created_at_ms) VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                     ON CONFLICT (sha256) DO NOTHING",
                    params![sha.to_hex(), i64_of(query.size), node, i64_of(query.job.get()), query.attempt.get(), now],
                )?;
                tx.execute(
                    "DELETE FROM blob_uploads WHERE node = ?1 AND sha256 = ?2",
                    params![node, sha.to_hex()],
                )?;
                Ok(Ok(current_status(tx, &node, &sha)?))
            }
        }
    });
    match result {
        Ok(Ok(status)) => axum::Json(status).into_response(),
        Ok(Err(())) => error(
            StatusCode::UNPROCESSABLE_ENTITY,
            BlobErrorCode::DigestMismatch,
            "the bytes do not match the digest; the upload was discarded",
            None,
        ),
        Err(e) => internal(e),
    }
}

/// `GET /v1/blobs/{sha256}`, with `Range: bytes=a-b` support.
pub(crate) async fn download(
    State(core): State<Arc<Core>>,
    UrlPath(sha): UrlPath<String>,
    headers: HeaderMap,
) -> Response {
    if authorised_node(&core, &headers).is_none() {
        return unauthorized("missing or invalid blob token");
    }
    let Ok(sha) = sha.parse::<Sha256Digest>() else {
        return error(
            StatusCode::NOT_FOUND,
            BlobErrorCode::NotFound,
            "not a SHA-256 digest",
            None,
        );
    };
    let size: Option<i64> = match core.read(|conn| {
        Ok(conn
            .query_row(
                "SELECT size FROM blobs WHERE sha256 = ?1",
                [sha.to_hex()],
                |r| r.get(0),
            )
            .optional()?)
    }) {
        Ok(size) => size,
        Err(e) => return internal(e),
    };
    let Some(size) = size.map(u64_of) else {
        return error(
            StatusCode::NOT_FOUND,
            BlobErrorCode::NotFound,
            "no such blob",
            None,
        );
    };
    let range = headers
        .get(header::RANGE)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| parse_range(v, size));
    let (start, end) = range.unwrap_or((0, size));
    let path = blob_path(&core.data_dir, &sha);
    let mut file = match tokio::fs::File::open(&path).await {
        Ok(file) => file,
        Err(e) => return internal(e),
    };
    if start > 0 {
        use tokio::io::AsyncSeekExt;
        if let Err(e) = file.seek(SeekFrom::Start(start)).await {
            return internal(e);
        }
    }
    let stream = futures_util::stream::unfold((file, end - start), |(mut file, left)| async move {
        use tokio::io::AsyncReadExt;
        if left == 0 {
            return None;
        }
        let mut buffer = vec![0u8; usize::try_from(left.min(256 * 1024)).unwrap_or(256 * 1024)];
        match file.read(&mut buffer).await {
            Ok(0) => None,
            Ok(n) => {
                buffer.truncate(n);
                Some((
                    Ok::<_, std::io::Error>(bytes::Bytes::from(buffer)),
                    (file, left - n as u64),
                ))
            }
            Err(e) => Some((Err(e), (file, 0))),
        }
    });
    let mut response = Response::new(Body::from_stream(stream.boxed()));
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/octet-stream"),
    );
    headers.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    if let Ok(length) = HeaderValue::from_str(&(end - start).to_string()) {
        headers.insert(header::CONTENT_LENGTH, length);
    }
    if range.is_some() {
        *response.status_mut() = StatusCode::PARTIAL_CONTENT;
        if let Ok(value) =
            HeaderValue::from_str(&format!("bytes {start}-{}/{size}", end.saturating_sub(1)))
        {
            response.headers_mut().insert(header::CONTENT_RANGE, value);
        }
    }
    response
}

/// Parses `bytes=a-b`, `bytes=a-` or `bytes=-n` into a half-open range within `size`.
fn parse_range(value: &str, size: u64) -> Option<(u64, u64)> {
    let spec = value.trim().strip_prefix("bytes=")?;
    if spec.contains(',') {
        return None;
    }
    let (a, b) = spec.split_once('-')?;
    let (start, end) = match (a.trim(), b.trim()) {
        ("", n) => {
            let n: u64 = n.parse().ok()?;
            (size.saturating_sub(n), size)
        }
        (a, "") => (a.parse().ok()?, size),
        (a, b) => (
            a.parse().ok()?,
            b.parse::<u64>().ok()?.saturating_add(1).min(size),
        ),
    };
    (start < end && start < size).then_some((start, end))
}

/// Removes partial uploads abandoned for longer than a day.
pub(crate) fn cleanup(core: &Core) -> Result<(), Fail> {
    let cutoff = now_ms() - PARTIAL_UPLOAD_TTL_MS;
    let stale: Vec<(String, String)> = core.write(|tx, _| {
        let mut stmt =
            tx.prepare("SELECT node, sha256 FROM blob_uploads WHERE updated_at_ms < ?1")?;
        let rows = stmt
            .query_map([cutoff], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<Result<Vec<(String, String)>, _>>()?;
        drop(stmt);
        tx.execute(
            "DELETE FROM blob_uploads WHERE updated_at_ms < ?1",
            [cutoff],
        )?;
        Ok(rows)
    })?;
    for (node, sha) in stale {
        if let Ok(sha) = sha.parse::<Sha256Digest>() {
            let _ = std::fs::remove_file(partial_path(&core.data_dir, &node, &sha));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uploads_keep_a_gigabyte_free_counting_unfinished_ones() {
        const GIB: u64 = 1024 * 1024 * 1024;
        assert!(!leaves_too_little(10 * GIB, 0, GIB));
        assert!(leaves_too_little(2 * GIB, 0, GIB + 1));
        assert!(leaves_too_little(10 * GIB, 8 * GIB, GIB + 1));
        assert!(leaves_too_little(GIB, u64::MAX, u64::MAX));
    }

    #[test]
    fn ranges() {
        assert_eq!(parse_range("bytes=0-9", 100), Some((0, 10)));
        assert_eq!(parse_range("bytes=90-", 100), Some((90, 100)));
        assert_eq!(parse_range("bytes=-10", 100), Some((90, 100)));
        assert_eq!(parse_range("bytes=50-500", 100), Some((50, 100)));
        assert_eq!(parse_range("bytes=100-", 100), None);
        assert_eq!(parse_range("items=0-1", 100), None);
    }
}
