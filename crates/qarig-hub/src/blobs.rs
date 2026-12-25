//! The blob endpoint on the node port (protocol §9) and the hub's blob store.
//!
//! Complete blobs live in `blobs/<sha256>`; partial uploads in
//! `blobs/partial/<node key>-<sha256>`, one per node, so one node's partial upload never
//! affects another's. Requests carry the connection's `blobToken`; uploads name the
//! attempt they belong to, which must be assigned to the uploading node, and count
//! against the job's and the node's byte budgets.
//!
//! The dispatching machine sends files the same way on the API port, before it dispatches a
//! job with them (`docs/api.md` §3.7).
//!
//! Files nodes and dispatching machines uploaded are removed `[hub] keep_files_days` after the
//! last attempt or job they belong to ended ([`Housekeeping`]), those no job was dispatched with
//! after a day; their rows stay with `removed_at_ms`, because
//! `artifacts` refers to them. A removed blob counts against no budget and reads as
//! missing, so it can be uploaded again. Files the hub had no room for are asked for again
//! once it has ([`collect_missing`]).

use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::extract::{Path as UrlPath, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use futures_util::StreamExt;
use qarig_platform::AgeClock;
use qarig_protocol::Sha256Digest;
use qarig_protocol::api::{StorageWarning, StorageWarningKind};
use qarig_protocol::domain::MAX_JOB_FILE_BYTES;
use qarig_protocol::ids::NodeName;
use qarig_protocol::node::CollectItem;
use qarig_protocol::node::auth::BlobToken;
use qarig_protocol::node::blob::{
    BlobError, BlobErrorCode, BlobState, BlobStatus, BlobUploadQuery,
};
use qarig_protocol::node::limits::{MAX_BLOB_BYTES, MAX_BLOB_CHUNK_BYTES};
use rusqlite::{Connection, OptionalExtension, params};
use sha2::{Digest, Sha256};

use crate::core::{Core, Effects, Fail};
use crate::layout::BLOBS_DIR_NAME;
use crate::store;
use crate::util::{i64_of, now_ms, u64_of};

/// The most blob bytes one job may upload (all its attempts).
pub(crate) const MAX_BLOB_BYTES_PER_JOB: u64 = 16 * 1024 * 1024 * 1024;

/// The most blob bytes one node may have uploaded or in progress.
pub(crate) const MAX_BLOB_BYTES_PER_NODE: u64 = 64 * 1024 * 1024 * 1024;

/// How long after a node was told that the hub has a blob its file is not removed, in
/// milliseconds: the `artifact` event that names it may still be on the way.
const HOLD_MS: i64 = 24 * 3600 * 1000;

/// How often expired files are removed and missing ones asked for again.
pub(crate) const HOUSEKEEPING: Duration = Duration::from_secs(3600);

/// How often the storage warnings are compared with those the board shows.
const WARNINGS: Duration = Duration::from_secs(60);

/// The most files removed in one transaction, which holds the database while it deletes
/// them.
const REMOVED_PER_BATCH: usize = 100;

/// How long a refused upload is remembered, in milliseconds. After that the node is asked
/// again even when nothing was freed: the file may be gone.
const REFUSED_MS: i64 = 24 * 3600 * 1000;

/// A limit an upload was refused for.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) enum Limit {
    /// The free space the hub keeps ([`MIN_FREE_DISK_BYTES`]).
    Disk,
    /// The bytes of one node ([`MAX_BLOB_BYTES_PER_NODE`]).
    Node(String),
    /// The bytes of one job ([`MAX_BLOB_BYTES_PER_JOB`]).
    Job(u64),
}

/// Per limit the size of the smallest upload refused for it, and when that was.
pub(crate) type RefusedUploads = std::collections::HashMap<Limit, (u64, i64)>;

/// How long an abandoned partial upload is kept, in milliseconds.
const PARTIAL_UPLOAD_TTL_MS: i64 = 24 * 3600 * 1000;

/// The free space the hub keeps on its data directory's disk: uploads that would leave
/// less (counting what unfinished uploads still have to send) are refused, so that the
/// database can always be written.
pub(crate) const MIN_FREE_DISK_BYTES: u64 = 1024 * 1024 * 1024;

/// Whether an upload of `size` bytes would break `limit`. Files that were removed do not
/// count. A disk whose free space cannot be read is not held against the upload.
fn exceeds(core: &Core, conn: &Connection, limit: &Limit, size: u64) -> Result<bool, Fail> {
    let stored = |column: &str, value: &dyn rusqlite::ToSql| -> Result<u64, Fail> {
        let bytes: i64 = conn.query_row(
            &format!(
                "SELECT (SELECT coalesce(sum(size), 0) FROM blobs
                          WHERE {column} = ?1 AND removed_at_ms IS NULL)
                      + (SELECT coalesce(sum(size), 0) FROM blob_uploads WHERE {column} = ?1)"
            ),
            [value],
            |r| r.get(0),
        )?;
        Ok(u64_of(bytes))
    };
    Ok(match limit {
        Limit::Job(job) => {
            stored("job", &i64_of(*job))?.saturating_add(size) > MAX_BLOB_BYTES_PER_JOB
        }
        Limit::Node(node) => stored("node", node)?.saturating_add(size) > MAX_BLOB_BYTES_PER_NODE,
        Limit::Disk => {
            let pending = pending_bytes(conn)?;
            qarig_platform::free_disk_bytes(&core.data_dir)
                .is_ok_and(|free| leaves_too_little(free, pending, size))
        }
    })
}

/// What unfinished uploads still have to send.
fn pending_bytes(conn: &Connection) -> Result<u64, Fail> {
    let pending: i64 = conn.query_row(
        "SELECT (SELECT coalesce(sum(size - received), 0) FROM blob_uploads)
              + (SELECT coalesce(sum(size - received), 0) FROM client_uploads)",
        [],
        |r| r.get(0),
    )?;
    Ok(u64_of(pending))
}

/// Remembers a refused upload, so that the board says so and the node is not asked for the
/// file again until there is room for it.
fn refuse(core: &Core, limit: Limit, size: u64, now: i64) {
    let new = {
        let mut refused = core
            .refused_uploads
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let entry = refused.get(&limit).copied();
        let smallest = entry.map_or(size, |(known, _)| known.min(size));
        refused.insert(limit, (smallest, now));
        entry.is_none()
    };
    if new {
        core.publish(crate::core::Change::Storage);
    }
}

/// Whether the hub has room under `limit`: for one more byte, and for the smallest upload
/// it refused lately.
fn has_room(core: &Core, conn: &Connection, limit: &Limit) -> Result<bool, Fail> {
    let refused = |core: &Core| {
        core.refused_uploads
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(limit)
            .copied()
    };
    let known = refused(core).filter(|(_, at)| now_ms().saturating_sub(*at) < REFUSED_MS);
    let room = !exceeds(core, conn, limit, known.map_or(1, |(size, _)| size.max(1)))?;
    if room || known.is_none() {
        core.refused_uploads
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(limit);
    }
    Ok(room)
}

/// Why the hub refuses files nodes upload, if it does (`BoardSnapshot.storageWarnings`).
pub(crate) fn storage_warnings(
    core: &Core,
    conn: &Connection,
) -> Result<Vec<StorageWarning>, Fail> {
    let mut warnings = Vec::new();
    if !has_room(core, conn, &Limit::Disk)? {
        warnings.push(StorageWarning {
            kind: StorageWarningKind::DiskLow,
            node: None,
            bytes: qarig_platform::free_disk_bytes(&core.data_dir).unwrap_or_default(),
            limit: MIN_FREE_DISK_BYTES,
        });
    }
    let mut stmt = conn.prepare(
        "SELECT node, sum(size) FROM (
             SELECT node, size FROM blobs WHERE node IS NOT NULL AND removed_at_ms IS NULL
             UNION ALL SELECT node, size FROM blob_uploads)
          GROUP BY node ORDER BY node",
    )?;
    let stored: Vec<(String, i64)> = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<Result<_, _>>()?;
    for (node, bytes) in stored {
        if !has_room(core, conn, &Limit::Node(node.clone()))? {
            warnings.push(StorageWarning {
                kind: StorageWarningKind::NodeLimit,
                node: Some(NodeName::new(node)),
                bytes: u64_of(bytes),
                limit: MAX_BLOB_BYTES_PER_NODE,
            });
        }
    }
    Ok(warnings)
}

/// Asks `node` for the files of its attempts that have not arrived
/// ([`store::uncollected_attempts`]), while the hub has room for them: a refusal costs the
/// node an upload and both sides a record.
pub(crate) fn collect_missing(
    core: &Core,
    conn: &Connection,
    fx: &mut Effects,
    node: &str,
    items: &[CollectItem],
    now: i64,
) -> Result<(), Fail> {
    if !has_room(core, conn, &Limit::Disk)? || !has_room(core, conn, &Limit::Node(node.to_owned()))?
    {
        return Ok(());
    }
    for missing in store::uncollected_attempts(conn, node, now, items)? {
        if has_room(core, conn, &Limit::Job(missing.job))? {
            fx.send(
                node,
                store::collect_frame(
                    missing.job,
                    missing.attempt,
                    missing.lease_epoch,
                    missing.items,
                ),
            );
        }
    }
    Ok(())
}

/// The periodic work on stored files, one step at a time so that it never holds the
/// database for long.
///
/// Whether a file has expired is judged with an [`AgeClock`]: two rounds an interval apart must
/// agree, so a clock that jumps ahead for a moment removes nothing. The first round after a
/// start therefore removes nothing.
#[derive(Debug)]
pub(crate) struct Housekeeping {
    interval: Duration,
    clock: AgeClock,
    next_round: Option<Instant>,
    /// Where the current round of removing expired files is, and the time it judges by;
    /// `None` between rounds.
    removing: Option<(String, i64)>,
    next_warnings: Option<Instant>,
    /// The warnings the board was told about.
    shown: Vec<(StorageWarningKind, Option<NodeName>)>,
}

impl Housekeeping {
    /// A round every `interval` ([`HOUSEKEEPING`] outside tests).
    pub(crate) fn new(interval: Duration) -> Self {
        Self {
            interval,
            clock: AgeClock::new(interval),
            next_round: None,
            removing: None,
            next_warnings: None,
            shown: Vec::new(),
        }
    }

    /// Called every second, with a monotonic time and the hub's clock.
    pub(crate) fn tick(&mut self, core: &Core, at: Instant, now: i64) {
        if let Err(e) = cleanup(core) {
            tracing::warn!(error = %e, "removing abandoned uploads failed");
        }
        if self.next_round.is_none_or(|next| at >= next) {
            // Every node was asked for its files when it connected: not in the first round.
            let first = self.next_round.is_none();
            self.next_round = Some(at + self.interval);
            if let Some(judged_at) = self.clock.reading(at, now) {
                self.removing = Some((String::new(), judged_at));
            }
            if !first && let Err(e) = ask_again(core, now) {
                tracing::warn!(error = %e, "asking for missing files failed");
            }
        }
        if let Some((after, judged_at)) = self.removing.take() {
            match remove_expired(core, &after, judged_at) {
                Ok(next) => self.removing = next.map(|after| (after, judged_at)),
                Err(e) => tracing::warn!(error = %e, "removing expired files failed"),
            }
        }
        if self.next_warnings.is_none_or(|next| at >= next) {
            self.next_warnings = Some(at + WARNINGS);
            match core.read(|conn| storage_warnings(core, conn)) {
                Ok(warnings) => {
                    let warnings: Vec<_> = warnings.into_iter().map(|w| (w.kind, w.node)).collect();
                    if warnings != self.shown {
                        self.shown = warnings;
                        core.publish(crate::core::Change::Storage);
                    }
                }
                Err(e) => tracing::warn!(error = %e, "checking the storage limits failed"),
            }
        }
    }
}

/// Asks every connected node for the files that have not arrived.
fn ask_again(core: &Core, now: i64) -> Result<(), Fail> {
    let nodes: Vec<(String, Vec<CollectItem>)> = core
        .live()
        .iter()
        .filter_map(|(name, live)| {
            let conn = live.conn.as_ref().filter(|conn| conn.ready)?;
            let protocol = conn.protocol?;
            let items = CollectItem::ALL
                .into_iter()
                .filter(|item| item.introduced_in() <= protocol)
                .collect();
            Some((name.clone(), items))
        })
        .collect();
    for (node, items) in nodes {
        core.write(|tx, fx| collect_missing(core, tx, fx, &node, &items, now))?;
    }
    Ok(())
}

/// Removes the next expired files after the digest `after`: those whose every attempt, and
/// every job dispatched with them, ended more than `[hub] keep_files_days` ago, unless whoever
/// sent them was told within [`HOLD_MS`] that the hub has them. So a file the dispatching
/// machine sent goes after a day when no job was dispatched with it, also when files are kept
/// for good. The hub's own blobs (skill bundles) never expire. Returns where to go on, `None`
/// when there are no more.
///
/// The files are deleted in the transaction that marks them, so no upload or status in
/// between relies on them. Should the hub stop before it commits, the next round finds them
/// gone and marks them.
fn remove_expired(core: &Core, after: &str, now: i64) -> Result<Option<String>, Fail> {
    let days = i64::from(core.config.hub.keep_files_days);
    // Kept for good: every end is recent.
    let cutoff = if days == 0 {
        i64::MIN
    } else {
        now - days * 24 * 3600 * 1000
    };
    core.write(|tx, _| {
        let mut stmt = tx.prepare(
            "SELECT b.sha256 FROM blobs b
              WHERE b.removed_at_ms IS NULL AND b.sha256 > ?1
                AND (b.from_client = 1 OR (b.node IS NOT NULL AND ?5))
                AND coalesce(b.held_at_ms, b.created_at_ms) < ?2
                AND NOT EXISTS (
                    SELECT 1 FROM attempts a
                     WHERE a.job = b.job AND a.attempt = b.attempt
                       AND (a.ended_at_ms IS NULL OR a.ended_at_ms >= ?3))
                AND NOT EXISTS (
                    SELECT 1 FROM artifacts f
                      JOIN attempts a ON a.job = f.job AND a.attempt = f.attempt
                     WHERE f.sha256 = b.sha256
                       AND (a.ended_at_ms IS NULL OR a.ended_at_ms >= ?3))
                AND NOT EXISTS (
                    SELECT 1 FROM job_files f JOIN jobs j ON j.id = f.job
                     WHERE f.sha256 = b.sha256
                       AND (j.finished_at_ms IS NULL OR j.finished_at_ms >= ?3))
              ORDER BY b.sha256 LIMIT ?4",
        )?;
        let expired: Vec<String> = stmt
            .query_map(
                params![
                    after,
                    now - HOLD_MS,
                    cutoff,
                    i64::try_from(REMOVED_PER_BATCH).unwrap_or(i64::MAX),
                    days > 0
                ],
                |r| r.get(0),
            )?
            .collect::<Result<_, _>>()?;
        drop(stmt);
        let mut removed = 0usize;
        for name in &expired {
            let Ok(sha) = name.parse::<Sha256Digest>() else {
                continue;
            };
            match std::fs::remove_file(blob_path(&core.data_dir, &sha)) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => {
                    tracing::warn!(error = %e, blob = %name, "an expired file cannot be removed yet");
                    continue;
                }
            }
            tx.execute(
                "UPDATE blobs SET removed_at_ms = ?2 WHERE sha256 = ?1",
                params![name, now],
            )?;
            removed += 1;
        }
        if removed > 0 {
            tracing::info!(removed, "removed expired files");
        }
        Ok(expired
            .last()
            .filter(|_| expired.len() == REMOVED_PER_BATCH)
            .cloned())
    })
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

/// What stands for the dispatching machine where files are kept by node.
const CLIENT_KEY: &str = "";

/// The directory of complete blobs.
pub(crate) fn blobs_dir(data_dir: &Path) -> PathBuf {
    data_dir.join(BLOBS_DIR_NAME)
}

pub(crate) fn blob_path(data_dir: &Path, sha: &Sha256Digest) -> PathBuf {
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
        // Also when a node uploaded the same bytes: from now on they are the hub's own, which
        // are never removed.
        "INSERT INTO blobs (sha256, size, created_at_ms) VALUES (?1, ?2, ?3)
         ON CONFLICT (sha256) DO UPDATE
            SET node = NULL, job = NULL, attempt = NULL, removed_at_ms = NULL, from_client = 0",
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

/// Why a file or a chunk of it is not taken.
pub(crate) enum Refusal {
    /// Something about the request or the limits.
    Because {
        /// The HTTP status.
        status: StatusCode,
        code: BlobErrorCode,
        message: String,
        /// How much the hub has, when that helps the sender to go on.
        current: Option<BlobStatus>,
    },
    /// The hub failed.
    Internal(String),
}

impl Refusal {
    fn new(
        status: StatusCode,
        code: BlobErrorCode,
        message: impl Into<String>,
        current: Option<BlobStatus>,
    ) -> Self {
        Self::Because {
            status,
            code,
            message: message.into(),
            current,
        }
    }

    fn internal(e: impl std::fmt::Display) -> Self {
        Self::Internal(e.to_string())
    }
}

/// Who sends a file, which says where its progress is kept and what it counts against.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Sender<'a> {
    /// A node, for one of its attempts.
    Node(&'a str, &'a BlobUploadQuery),
    /// The dispatching machine.
    Client,
}

impl Sender<'_> {
    /// Its key among the partial files; no node has an empty name.
    fn key(&self) -> &str {
        match self {
            Self::Node(name, _) => name,
            Self::Client => CLIENT_KEY,
        }
    }

    fn limits(&self) -> Vec<(Limit, &'static str)> {
        let mut limits = Vec::new();
        if let Self::Node(name, query) = self {
            limits.push((
                Limit::Job(query.job.get()),
                "the job's blob budget is used up",
            ));
            limits.push((
                Limit::Node((*name).to_owned()),
                "the node's blob budget is used up",
            ));
        }
        limits.push((Limit::Disk, "the hub's disk is almost full"));
        limits
    }

    fn begin(&self, tx: &Connection, sha: &Sha256Digest, size: u64) -> Result<(), Fail> {
        let now = now_ms();
        match self {
            Self::Node(name, query) => tx.execute(
                "INSERT INTO blob_uploads (node, sha256, job, attempt, lease_epoch, size, received, created_at_ms, updated_at_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, 0, ?7, ?7)",
                params![name, sha.to_hex(), i64_of(query.job.get()), query.attempt.get(), i64_of(query.lease_epoch.get()), i64_of(size), now],
            )?,
            Self::Client => tx.execute(
                "INSERT INTO client_uploads (sha256, size, received, created_at_ms, updated_at_ms) VALUES (?1, ?2, 0, ?3, ?3)",
                params![sha.to_hex(), i64_of(size), now],
            )?,
        };
        Ok(())
    }

    fn advance(&self, tx: &Connection, sha: &Sha256Digest, received: u64) -> Result<(), Fail> {
        let (received, now) = (i64_of(received), now_ms());
        match self {
            Self::Node(name, _) => tx.execute(
                "UPDATE blob_uploads SET received = ?3, updated_at_ms = ?4 WHERE node = ?1 AND sha256 = ?2",
                params![name, sha.to_hex(), received, now],
            )?,
            Self::Client => tx.execute(
                "UPDATE client_uploads SET received = ?2, updated_at_ms = ?3 WHERE sha256 = ?1",
                params![sha.to_hex(), received, now],
            )?,
        };
        Ok(())
    }

    fn forget(&self, tx: &Connection, sha: &Sha256Digest) -> Result<(), Fail> {
        match self {
            Self::Node(name, _) => tx.execute(
                "DELETE FROM blob_uploads WHERE node = ?1 AND sha256 = ?2",
                params![name, sha.to_hex()],
            )?,
            Self::Client => tx.execute(
                "DELETE FROM client_uploads WHERE sha256 = ?1",
                [sha.to_hex()],
            )?,
        };
        Ok(())
    }

    /// Records the complete file. Uploaded again after its file was removed: stored, and
    /// counted for this upload. A stored one stays as it is.
    fn store(&self, tx: &Connection, sha: &Sha256Digest, size: u64) -> Result<(), Fail> {
        let (node, job, attempt) = match self {
            Self::Node(name, query) => (
                Some(*name),
                Some(i64_of(query.job.get())),
                Some(query.attempt.get()),
            ),
            Self::Client => (None, None, None),
        };
        tx.execute(
            "INSERT INTO blobs (sha256, size, node, job, attempt, created_at_ms, from_client) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT (sha256) DO UPDATE
                SET node = excluded.node, job = excluded.job, attempt = excluded.attempt,
                    created_at_ms = excluded.created_at_ms, from_client = excluded.from_client, removed_at_ms = NULL
              WHERE removed_at_ms IS NOT NULL",
            params![sha.to_hex(), i64_of(size), node, job, attempt, now_ms(), node.is_none()],
        )?;
        Ok(())
    }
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
            "SELECT size FROM blobs WHERE sha256 = ?1 AND removed_at_ms IS NULL",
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
            "SELECT received, size FROM blob_uploads WHERE node = ?1 AND sha256 = ?2
             UNION ALL SELECT received, size FROM client_uploads WHERE ?1 = '' AND sha256 = ?2",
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

/// [`current_status`] as an answer to who sends it: one that says "complete" keeps the file
/// for a while ([`HOLD_MS`]).
fn answered_status(conn: &Connection, node: &str, sha: &Sha256Digest) -> Result<BlobStatus, Fail> {
    let status = current_status(conn, node, sha)?;
    if status.state == BlobState::Complete {
        conn.execute(
            "UPDATE blobs SET held_at_ms = ?2 WHERE sha256 = ?1",
            params![sha.to_hex(), now_ms()],
        )?;
    }
    Ok(status)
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
    match core.write(|tx, _| answered_status(tx, &node, &sha)) {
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
    match core.read(|conn| assigned(conn, &node, &query)) {
        Ok(true) => {}
        Ok(false) => return unauthorized("the attempt is not assigned to this node"),
        Err(e) => return internal(e),
    }
    let sender = Sender::Node(&node, &query);
    match receive(&core, sender, &sha, query.offset, query.size, body).await {
        Ok(status) => axum::Json(status).into_response(),
        Err(Refusal::Because {
            status,
            code,
            message,
            current,
        }) => error(status, code, message, current),
        Err(Refusal::Internal(e)) => internal(e),
    }
}

/// Whether the attempt an upload names is assigned to `node`.
fn assigned(conn: &Connection, node: &str, query: &BlobUploadQuery) -> Result<bool, Fail> {
    let owner: Option<(String, i64)> = conn
        .query_row(
            "SELECT node, lease_epoch FROM attempts WHERE job = ?1 AND attempt = ?2",
            params![i64_of(query.job.get()), query.attempt.get()],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    Ok(owner.is_some_and(|(n, e)| n == node && u64_of(e) == query.lease_epoch.get()))
}

/// How much the hub has of a file the dispatching machine wants to send.
pub(crate) fn client_status(core: &Core, sha: &Sha256Digest) -> Result<BlobStatus, Fail> {
    core.write(|tx, _| answered_status(tx, CLIENT_KEY, sha))
}

/// Takes the chunk at `offset` of the file `sha`, which has `size` bytes. The last one makes
/// it complete, once its digest was checked.
pub(crate) async fn receive(
    core: &Core,
    sender: Sender<'_>,
    sha: &Sha256Digest,
    offset: u64,
    size: u64,
    body: Body,
) -> Result<BlobStatus, Refusal> {
    let most = match sender {
        Sender::Node(..) => MAX_BLOB_BYTES,
        Sender::Client => MAX_JOB_FILE_BYTES,
    };
    if size > most {
        return Err(Refusal::new(
            StatusCode::PAYLOAD_TOO_LARGE,
            BlobErrorCode::TooLarge,
            format!("files are limited to {most} bytes"),
            None,
        ));
    }
    let key = sender.key();
    let _serial = blob_lock(core, key, sha).await;
    // Check state and budgets before reading the body.
    let checked = core
        .write(|tx, _| {
            let current = answered_status(tx, key, sha)?;
            let conflict = |code, why: &str, current| {
                Ok(Err(Refusal::new(
                    StatusCode::CONFLICT,
                    code,
                    why,
                    Some(current),
                )))
            };
            match current.state {
                BlobState::Complete => return Ok(Ok(Some(current))),
                BlobState::Partial => {
                    if current.size != Some(size) {
                        return conflict(
                            BlobErrorCode::SizeMismatch,
                            "size differs from earlier chunks",
                            current,
                        );
                    }
                    if current.received != offset {
                        return conflict(
                            BlobErrorCode::OffsetMismatch,
                            "offset is not the received byte count",
                            current,
                        );
                    }
                }
                BlobState::Missing => {
                    if offset != 0 {
                        return conflict(
                            BlobErrorCode::OffsetMismatch,
                            "offset is not the received byte count",
                            current,
                        );
                    }
                    for (limit, why) in sender.limits() {
                        if exceeds(core, tx, &limit, size)? {
                            // Only nodes are asked for their files again.
                            if matches!(sender, Sender::Node(..)) {
                                refuse(core, limit, size, now_ms());
                            }
                            return Ok(Err(Refusal::new(
                                StatusCode::PAYLOAD_TOO_LARGE,
                                BlobErrorCode::TooLarge,
                                why,
                                Some(current),
                            )));
                        }
                    }
                    sender.begin(tx, sha, size)?;
                }
            }
            Ok(Ok(None))
        })
        .map_err(Refusal::internal)??;
    if let Some(complete) = checked {
        return Ok(complete);
    }
    let limit = usize::try_from(MAX_BLOB_CHUNK_BYTES).unwrap_or(usize::MAX);
    let bytes = match tokio::time::timeout(CHUNK_TIMEOUT, axum::body::to_bytes(body, limit)).await {
        Ok(Ok(bytes)) => bytes,
        Ok(Err(_)) => {
            return Err(Refusal::new(
                StatusCode::PAYLOAD_TOO_LARGE,
                BlobErrorCode::TooLarge,
                format!("chunks are limited to {MAX_BLOB_CHUNK_BYTES} bytes"),
                None,
            ));
        }
        // A stalled sender (a half-open tunnel) gives the blob up for its retries.
        Err(_) => {
            return Err(Refusal::new(
                StatusCode::SERVICE_UNAVAILABLE,
                BlobErrorCode::Timeout,
                format!(
                    "the chunk did not arrive within {} s",
                    CHUNK_TIMEOUT.as_secs()
                ),
                None,
            ));
        }
    };
    let end = offset + bytes.len() as u64;
    if end > size {
        return Err(Refusal::new(
            StatusCode::PAYLOAD_TOO_LARGE,
            BlobErrorCode::TooLarge,
            "the chunk goes beyond the declared size",
            None,
        ));
    }
    let partial = partial_path(&core.data_dir, key, sha);
    let complete = end == size;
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
        Ok(Err(e)) => return Err(Refusal::internal(e)),
        Err(e) => return Err(Refusal::internal(e)),
    };
    let partial = partial_path(&core.data_dir, key, sha);
    core.write(|tx, _| match digest {
        None => {
            sender.advance(tx, sha, end)?;
            Ok(Ok(current_status(tx, key, sha)?))
        }
        Some(actual) if actual != *sha => {
            sender.forget(tx, sha)?;
            let _ = std::fs::remove_file(&partial);
            Ok(Err(Refusal::new(
                StatusCode::UNPROCESSABLE_ENTITY,
                BlobErrorCode::DigestMismatch,
                "the bytes do not match the digest; the upload was discarded",
                None,
            )))
        }
        Some(_) => {
            let target = blob_path(&core.data_dir, sha);
            if target.exists() {
                let _ = std::fs::remove_file(&partial);
            } else {
                std::fs::rename(&partial, &target)
                    .map_err(|e| Fail::Other(format!("{}: {e}", target.display())))?;
            }
            sender.store(tx, sha, size)?;
            sender.forget(tx, sha)?;
            Ok(Ok(answered_status(tx, key, sha)?))
        }
    })
    .map_err(Refusal::internal)?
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
    serve(&core, sha, &headers).await
}

/// Answers with a stored file, or the part of it `Range` asks for.
pub(crate) async fn serve(core: &Core, sha: Sha256Digest, headers: &HeaderMap) -> Response {
    let found: Option<(i64, bool)> = match core.read(|conn| {
        Ok(conn
            .query_row(
                "SELECT size, removed_at_ms IS NOT NULL FROM blobs WHERE sha256 = ?1",
                [sha.to_hex()],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?)
    }) {
        Ok(found) => found,
        Err(e) => return internal(e),
    };
    let expired = || {
        error(
            StatusCode::GONE,
            BlobErrorCode::Expired,
            "the file has expired: the hub removed it (`[hub] keep_files_days`)",
            None,
        )
    };
    let size = match found {
        Some((_, true)) => return expired(),
        Some((size, false)) => u64_of(size),
        None => {
            return error(
                StatusCode::NOT_FOUND,
                BlobErrorCode::NotFound,
                "no such blob",
                None,
            );
        }
    };
    let range = headers
        .get(header::RANGE)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| parse_range(v, size));
    let (start, end) = range.unwrap_or((0, size));
    let path = blob_path(&core.data_dir, &sha);
    let mut file = match tokio::fs::File::open(&path).await {
        Ok(file) => file,
        // Removed since the row was read.
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return expired(),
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
fn cleanup(core: &Core) -> Result<(), Fail> {
    let cutoff = now_ms() - PARTIAL_UPLOAD_TTL_MS;
    let stale: Vec<(String, String)> = core.write(|tx, _| {
        let mut stmt = tx.prepare(
            "SELECT node, sha256 FROM blob_uploads WHERE updated_at_ms < ?1
             UNION ALL SELECT '', sha256 FROM client_uploads WHERE updated_at_ms < ?1",
        )?;
        let rows = stmt
            .query_map([cutoff], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<Result<Vec<(String, String)>, _>>()?;
        drop(stmt);
        for table in ["blob_uploads", "client_uploads"] {
            tx.execute(
                &format!("DELETE FROM {table} WHERE updated_at_ms < ?1"),
                [cutoff],
            )?;
        }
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
pub(crate) mod tests {
    use super::*;

    #[test]
    fn uploads_keep_a_gigabyte_free_counting_unfinished_ones() {
        const GIB: u64 = 1024 * 1024 * 1024;
        assert!(!leaves_too_little(10 * GIB, 0, GIB));
        assert!(leaves_too_little(2 * GIB, 0, GIB + 1));
        assert!(leaves_too_little(10 * GIB, 8 * GIB, GIB + 1));
        assert!(leaves_too_little(GIB, u64::MAX, u64::MAX));
    }

    const DAY: i64 = 24 * 3600 * 1000;

    /// A hub with the node `n` and the ended jobs 1 to 9; job `j` ended `j * 10` days
    /// before [`NOW`].
    pub(crate) fn core() -> Result<(Core, tempfile::TempDir), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        std::fs::create_dir_all(blobs_dir(dir.path()))?;
        let core = Core::new(crate::core::CoreParts {
            data_dir: dir.path().to_path_buf(),
            config: qarig_protocol::config::HubConfig::default(),
            api_addr: std::net::SocketAddr::from(([127, 0, 0, 1], 0)),
            db: crate::db::open_in_memory()?,
            api_token: String::new(),
            account_hmac_key: qarig_protocol::node::auth::AccountHmacKey::random(),
            node_keys: crate::keys::NodeKeys::load(&dir.path().join("node-keys"))?,
            first_change_id: 0,
            job_at_start: 0,
            agent_hashes: std::collections::HashMap::new(),
        });
        core.write(|tx, _| {
            tx.execute_batch(&format!(
                "INSERT INTO nodes (name, created_at_ms) VALUES ('n', 1);
                 INSERT INTO tasks (id, created_at_ms) VALUES ('t', 1);
                 INSERT INTO agent_defs (hash, runtime, permissions, verdict_mode, definition_json,
                                         first_used_at_ms)
                     VALUES (printf('%064d', 1), 'codex', 'read-only', 'none', '{{}}', 1);
                 WITH RECURSIVE j (id) AS (SELECT 1 UNION ALL SELECT id + 1 FROM j WHERE id < 9)
                 INSERT INTO jobs (id, task, title, agent, agent_def, runtime, prompt,
                                   workspace_json, requires_json, state, outcome, attempts,
                                   queued_at_ms, finished_at_ms)
                 SELECT id, 't', 't', 'a', printf('%064d', 1), 'codex', 'p', '{{}}', '{{}}',
                        'finished', 'completed', 1, 1, 2 FROM j;
                 INSERT INTO attempts (job, attempt, node, lease_epoch, phase, assigned_at_ms,
                                       ended_at_ms, outcome, node_outcome, process_end)
                 SELECT id, 1, 'n', id, 'ended', 1, {NOW} - id * 10 * {DAY}, 'completed',
                        'completed', 'exited' FROM jobs;"
            ))?;
            Ok(())
        })?;
        Ok((core, dir))
    }

    const NOW: i64 = 1_800_000_000_000;

    /// Stores a blob node `n` uploaded for `job` 100 days ago, reported by the attempts of
    /// `artifacts`.
    fn stored(
        core: &Core,
        content: &str,
        job: i64,
        artifacts: &[i64],
    ) -> Result<Sha256Digest, Fail> {
        let sha = Sha256Digest::of(content.as_bytes());
        std::fs::write(blob_path(&core.data_dir, &sha), content)
            .map_err(|e| Fail::Other(e.to_string()))?;
        core.write(|tx, _| {
            tx.execute(
                "INSERT INTO blobs (sha256, size, node, job, attempt, created_at_ms)
                 VALUES (?1, ?2, 'n', ?3, 1, ?4)",
                params![sha.to_hex(), i64_of(content.len() as u64), job, NOW - 100 * DAY],
            )?;
            for job in artifacts {
                tx.execute(
                    "INSERT INTO artifacts (job, attempt, node, kind, name, sha256, size, created_at_ms)
                     VALUES (?1, 1, 'n', 'raw_output', 'raw', ?2, 1, 1)",
                    params![job, sha.to_hex()],
                )?;
            }
            Ok(())
        })?;
        Ok(sha)
    }

    fn round(core: &Core, now: i64) -> Result<(), Fail> {
        let mut after = Some(String::new());
        while let Some(from) = after {
            after = remove_expired(core, &from, now)?;
        }
        Ok(())
    }

    fn there(core: &Core, sha: &Sha256Digest) -> bool {
        let marked = core
            .read(|conn| current_status(conn, "n", sha))
            .map(|s| s.state);
        let file = blob_path(&core.data_dir, sha).is_file();
        assert_eq!(file, matches!(marked, Ok(BlobState::Complete)));
        file
    }

    /// Files go 30 days after every attempt they belong to ended; the rest of the rules
    /// keeps each of the others alone.
    #[test]
    fn files_expire_when_every_attempt_ended_long_ago() -> Result<(), Box<dyn std::error::Error>> {
        let (core, _dir) = core()?;
        let old = stored(&core, "old", 4, &[4])?;
        let shared_old = stored(&core, "shared by old jobs", 4, &[4, 5])?;
        let never_reported = stored(&core, "no artifact", 5, &[])?;
        let young = stored(&core, "young", 2, &[2])?;
        let shared = stored(&core, "a young job has it too", 5, &[5, 1])?;
        let uploader_young = stored(&core, "its uploader is young", 1, &[5])?;
        let running = stored(&core, "running, not reported", 6, &[])?;
        let running_too = stored(&core, "a running job has it too", 4, &[6])?;
        let just_answered = stored(&core, "just answered", 4, &[4])?;
        let bundle = stored(&core, "also a skill bundle", 4, &[4])?;
        core.write(|tx, _| {
            tx.execute(
                "UPDATE attempts SET phase = 'running', ended_at_ms = NULL WHERE job = 6",
                [],
            )?;
            tx.execute(
                "UPDATE blobs SET held_at_ms = ?2 WHERE sha256 = ?1",
                params![just_answered.to_hex(), NOW - DAY / 2],
            )?;
            store_own(&core.data_dir, tx, &bundle, b"also a skill bundle")
        })?;
        round(&core, NOW)?;
        for gone in [&old, &shared_old, &never_reported] {
            assert!(!there(&core, gone));
        }
        for kept in [
            &young,
            &shared,
            &uploader_young,
            &running,
            &running_too,
            &just_answered,
            &bundle,
        ] {
            assert!(there(&core, kept));
        }
        // The rows stay, and what is removed counts against no budget.
        let (rows, stored): (i64, i64) = core.read(|conn| {
            Ok(conn.query_row(
                "SELECT count(*), sum(CASE WHEN removed_at_ms IS NULL THEN 1 ELSE 0 END) FROM blobs",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?)
        })?;
        assert_eq!((rows, stored), (10, 7));
        // A day after the answer nothing holds that one.
        round(&core, NOW + DAY)?;
        assert!(!there(&core, &just_answered));
        // The hub's own bundle is written again when its file had expired.
        core.write(|tx, _| store_own(&core.data_dir, tx, &old, b"old"))?;
        round(&core, NOW + 1000 * DAY)?;
        assert!(there(&core, &old));
        Ok(())
    }

    #[test]
    fn a_round_removes_every_expired_file_and_zero_days_none()
    -> Result<(), Box<dyn std::error::Error>> {
        let (mut core, _dir) = core()?;
        let blobs = (0..REMOVED_PER_BATCH * 2 + 5)
            .map(|n| stored(&core, &format!("blob {n}"), 4, &[4]))
            .collect::<Result<Vec<_>, _>>()?;
        core.config.hub.keep_files_days = 0;
        round(&core, NOW)?;
        assert!(blobs.iter().all(|sha| there(&core, sha)));
        core.config.hub.keep_files_days = 30;
        assert!(
            remove_expired(&core, "", NOW)?.is_some(),
            "one batch at a time"
        );
        round(&core, NOW)?;
        assert!(!blobs.iter().any(|sha| there(&core, sha)));
        Ok(())
    }

    /// One round finds the time; the next removes what both rounds find expired. A clock that
    /// jumps ahead in between makes nothing old.
    #[test]
    fn a_jump_of_the_clock_removes_no_file() -> Result<(), Box<dyn std::error::Error>> {
        let (core, _dir) = core()?;
        let old = stored(&core, "old", 4, &[4])?;
        let young = stored(&core, "young", 2, &[2])?;
        let hour = HOUSEKEEPING;
        let start = Instant::now();
        let mut files = Housekeeping::new(hour);
        files.tick(&core, start, NOW);
        files.tick(&core, start + hour / 2, NOW + 100 * DAY);
        assert!(there(&core, &old), "one round is not enough");
        files.tick(&core, start + hour, NOW + 100 * DAY);
        assert!(!there(&core, &old));
        assert!(there(&core, &young), "only a jump makes it old");
        files.tick(&core, start + hour * 2, NOW + 1);
        assert!(there(&core, &young));
        files.tick(&core, start + hour * 3, NOW + 11 * DAY);
        assert!(there(&core, &young));
        files.tick(&core, start + hour * 4, NOW + 11 * DAY);
        assert!(!there(&core, &young));
        Ok(())
    }

    /// A file that is gone although its row says otherwise (the hub stopped between the
    /// deletion and the commit) is marked in the next round.
    #[test]
    fn a_deletion_that_was_not_recorded_is_recorded_later() -> Result<(), Box<dyn std::error::Error>>
    {
        let (core, _dir) = core()?;
        let sha = stored(&core, "old", 4, &[4])?;
        std::fs::remove_file(blob_path(&core.data_dir, &sha))?;
        round(&core, NOW)?;
        assert!(!there(&core, &sha));
        Ok(())
    }

    /// While a limit keeps files out, the board says so and nodes are not asked for files;
    /// once there is room they are, for two weeks.
    #[test]
    fn missing_files_are_asked_for_while_there_is_room() -> Result<(), Box<dyn std::error::Error>> {
        let (core, _dir) = core()?;
        let (tx, mut queue) = tokio::sync::mpsc::unbounded_channel();
        core.live().entry("n".to_owned()).or_default().conn = Some(crate::core::ConnInfo {
            id: 1,
            tx,
            blob_token: BlobToken::random(),
            compatible: true,
            protocol: Some(qarig_protocol::node::PROTOCOL_VERSION),
            ready: true,
            online_since_ms: 0,
            revoked_sent: std::collections::HashSet::new(),
            lost_state_sign: false,
            highest_lease_epoch: 0,
        });
        let mut asked = |core: &Core, now: i64| -> Result<Vec<u64>, Fail> {
            ask_again(core, now)?;
            let mut jobs = Vec::new();
            while let Ok(crate::core::Outgoing::Frame(frame)) = queue.try_recv() {
                if let qarig_protocol::node::HubFrame::Collect(collect) = *frame {
                    jobs.push(collect.job.get());
                }
            }
            Ok(jobs)
        };
        // Job 1 ended 10 days ago, job 2 already 20.
        assert_eq!(asked(&core, NOW)?, [1]);
        assert_eq!(asked(&core, NOW + 5 * DAY)?, Vec::<u64>::new());

        let kinds = |core: &Core| -> Result<Vec<StorageWarningKind>, Fail> {
            let warnings = core.read(|conn| storage_warnings(core, conn))?;
            Ok(warnings.into_iter().map(|w| w.kind).collect())
        };
        assert_eq!(kinds(&core)?, []);
        // The node's budget is nearly used up; a file did not fit.
        core.write(|tx, _| {
            tx.execute(
                "INSERT INTO blobs (sha256, size, node, job, attempt, created_at_ms)
                 VALUES (?1, ?2, 'n', 9, 1, 1)",
                params!["f".repeat(64), i64_of(MAX_BLOB_BYTES_PER_NODE - 10)],
            )?;
            Ok(())
        })?;
        assert_eq!(kinds(&core)?, [], "small files still fit");
        refuse(&core, Limit::Node("n".into()), 11, now_ms());
        assert_eq!(kinds(&core)?, [StorageWarningKind::NodeLimit]);
        assert_eq!(asked(&core, NOW)?, Vec::<u64>::new());
        // The old file expires: room again.
        round(&core, NOW)?;
        assert_eq!(kinds(&core)?, []);
        assert_eq!(asked(&core, NOW)?, [1]);

        // A job whose own budget is used up is left out alone.
        refuse(&core, Limit::Job(1), MAX_BLOB_BYTES_PER_JOB + 1, now_ms());
        assert_eq!(asked(&core, NOW)?, Vec::<u64>::new());
        assert_eq!(kinds(&core)?, []);
        // A refusal of long ago is no reason any more.
        refuse(
            &core,
            Limit::Job(1),
            MAX_BLOB_BYTES_PER_JOB + 1,
            now_ms() - 2 * DAY,
        );
        assert_eq!(asked(&core, NOW)?, [1]);
        // No disk is that large.
        refuse(&core, Limit::Disk, u64::MAX, now_ms());
        assert_eq!(kinds(&core)?, [StorageWarningKind::DiskLow]);
        assert_eq!(asked(&core, NOW)?, Vec::<u64>::new());
        Ok(())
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
