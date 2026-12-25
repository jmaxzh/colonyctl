//! The node's persistent state in `node.db`: its identity and event stream, the outbox
//! and the launch records (`docs/protocol.md` §6, `docs/data-model.md` §6).
//!
//! Every event is committed to the outbox before it is sent. Each commit assigns the
//! next sequence numbers of the stream in one transaction, together with whatever state
//! change the event reports (for example `launching` with `job_accepted`). Before an
//! event is written, known secret values are masked in every string and key and the
//! event is fitted to [`MAX_EVENT_BYTES`]; when the backlog exceeds `[node]
//! max_outbox_bytes` (or the disk falls below `min_free_disk_bytes`), telemetry is
//! replaced by `dropped` markers first, then output text is cut to a summary; lifecycle
//! events are never dropped. Acknowledged rows are deleted in chunks of at most
//! [`DELETE_CHUNK`] rows per transaction.
//!
//! The store is used from async code but its operations are synchronous and short (spike
//! S2: a batch commit takes 2 to 35 ms at p99 on the default data directory).

use std::collections::HashMap;
use std::path::PathBuf;
use std::str::FromStr;
use std::sync::{Mutex, MutexGuard, PoisonError};

use qarig_platform::AttemptMarker;
use qarig_protocol::Timestamp;
use qarig_protocol::ids::{BootId, Generation, InstanceId, JobId, LeaseEpoch, Seq, StreamId};
use qarig_protocol::node::limits::{MAX_EVENT_BYTES, MAX_EVENTS_PER_BATCH, MAX_FRAME_BYTES};
use qarig_protocol::node::{
    Ack, DroppedEvent, EventBatch, EventClass, EventEnvelope, JobKey, KnownEvent, NodeEvent,
    OutboxStats, StreamPosition,
};
use qarig_protocol::steps::truncate_text;
use qarig_protocol::usage::UsageSource;
use qarig_runtimes::Redactor;
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde_json::Value;
use tokio::sync::Notify;

use crate::db::DbError;

/// The most acknowledged rows deleted in one transaction, so that write locks stay short
/// on slow disks (spike S2).
pub(crate) const DELETE_CHUNK: usize = 1000;

/// Room left in an event's size budget for its envelope (`seq`, `nodeTime`, `bootId`,
/// `movedFrom`).
pub(crate) const ENVELOPE_OVERHEAD: usize = 1024;

/// How long output text is after it was cut to a summary under backlog pressure.
pub(crate) const SUMMARY_BYTES: usize = 1024;

/// Room left in a frame for the `event_batch` wrapper.
const FRAME_OVERHEAD: usize = 1024;

/// The string limits tried, in order, when an event is larger than [`MAX_EVENT_BYTES`].
const CUT_STEPS: [usize; 4] = [16 * 1024, 4 * 1024, SUMMARY_BYTES, 256];

/// An event to commit, with the node time it happened at.
#[derive(Debug, Clone)]
pub(crate) struct NewEvent {
    /// The event.
    pub event: NodeEvent,
    /// When it happened (node clock).
    pub node_time: Timestamp,
}

impl From<KnownEvent> for NewEvent {
    fn from(event: KnownEvent) -> Self {
        Self {
            event: NodeEvent::Known(event),
            node_time: Timestamp::now(),
        }
    }
}

/// Who the node is and which stream it speaks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct StreamIdentity {
    /// The stream.
    pub stream_id: StreamId,
    /// Its generation for this run.
    pub generation: Generation,
}

/// What `authenticate` reports about the outbox and the commands seen.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct Position {
    /// The highest sequence number assigned in the stream.
    pub highest_seq: Option<Seq>,
    /// The acknowledgement position.
    pub acked_seq: Option<Seq>,
    /// The highest lease epoch seen in any `start_job`.
    pub highest_lease_epoch: Option<LeaseEpoch>,
    /// The highest job id seen in any `start_job`.
    pub highest_job_id: Option<JobId>,
    /// The highest lease epoch of earlier registrations ([`Store::claim`]).
    pub foreign_lease_epoch: Option<LeaseEpoch>,
}

/// Backlog limits of the outbox.
#[derive(Debug, Clone, Default)]
pub(crate) struct OutboxLimits {
    /// `[node] max_outbox_bytes`.
    pub max_bytes: u64,
    /// `[node] min_free_disk_bytes`.
    pub min_free_disk: u64,
    /// The directory whose disk is watched; `None` disables the watermark.
    pub disk_path: Option<PathBuf>,
}

/// What became of an acknowledgement.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AckOutcome {
    /// For another stream or generation, or beyond the highest sequence number.
    Ignored,
    /// Not above the current position.
    Unchanged,
    /// The position moved and this many rows were deleted.
    Acked {
        /// The new position.
        upto: u64,
        /// Rows deleted.
        deleted: usize,
    },
}

/// Where sending stands on one connection: the highest sequence number sent per class.
/// Within a class, events are sent in sequence order; across classes lifecycle goes
/// first.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SendCursor {
    stream_id: StreamId,
    after: [u64; 3],
}

impl SendCursor {
    /// A cursor that sends everything after `position` in `stream_id`.
    pub fn new(stream_id: StreamId, position: u64) -> Self {
        Self {
            stream_id,
            after: [position; 3],
        }
    }
}

/// A launch record (table `launches`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LaunchRow {
    pub lease_epoch: u64,
    pub job: u64,
    pub attempt: u32,
    pub job_key: Option<JobKey>,
    pub state: String,
    pub boot_id: String,
    pub marker: String,
    pub pid: Option<u32>,
    pub process_start_time: Option<u64>,
    pub session_id: Option<String>,
    pub stop_requested: bool,
    pub resources: Vec<String>,
    pub finished_json: Option<String>,
}

struct StreamState {
    stream_id: StreamId,
    generation: Generation,
    next_seq: u64,
    acked_seq: u64,
}

struct Inner {
    conn: Connection,
    stream: StreamState,
    /// The highest sequence number sent per class during this run. Rows at or below it
    /// may be in the hub already and are never rewritten (a resent event whose content
    /// differs would make the hub treat the outbox as restored).
    max_sent: [u64; 3],
    /// The bytes of the current stream's rows, kept as they change (summing them from
    /// the table reads every row whole, overflow pages included).
    bytes: u64,
    /// When the free disk space was last checked, and whether it was below the
    /// watermark then.
    disk_checked: Option<(std::time::Instant, bool)>,
    dropped_events: u64,
    /// `usage` events replaced by `dropped` markers under backlog pressure, by lease epoch
    /// and usage source, until a `usage_summary` reports them
    /// ([`Store::take_dropped_usage`]).
    dropped_usage: HashMap<(u64, String), u64>,
    commits: u64,
}

/// How long a free disk space reading is reused.
const DISK_CHECK_INTERVAL: std::time::Duration = std::time::Duration::from_secs(5);

/// The node's database, shared by the hub connection and job execution.
pub(crate) struct Store {
    inner: Mutex<Inner>,
    instance_id: InstanceId,
    boot_id: BootId,
    redactor: Redactor,
    limits: OutboxLimits,
    committed: Notify,
}

impl std::fmt::Debug for Store {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Store")
            .field("instance_id", &self.instance_id)
            .finish_non_exhaustive()
    }
}

/// The node's clock, in milliseconds since the Unix epoch.
pub(crate) fn now_ms() -> i64 {
    i64::try_from(Timestamp::now().unix_millis()).unwrap_or(i64::MAX)
}

fn corrupt(what: impl std::fmt::Display) -> DbError {
    DbError::Corrupt(what.to_string())
}

/// A lease epoch as the database keeps it.
pub(crate) fn epoch_i64(epoch: LeaseEpoch) -> i64 {
    to_i64(epoch.get())
}

fn to_i64(value: u64) -> i64 {
    i64::try_from(value).unwrap_or(i64::MAX)
}

fn to_u64(value: i64) -> u64 {
    u64::try_from(value).unwrap_or_default()
}

fn priority(class: EventClass) -> usize {
    match class {
        EventClass::Lifecycle => 0,
        EventClass::Telemetry => 1,
        EventClass::Output => 2,
    }
}

impl Store {
    /// Opens the store on a migrated database: creates the identity on first use,
    /// otherwise increments the stream's generation (this is a new run of the node
    /// program), and finishes deleting acknowledged rows a crash interrupted.
    pub fn open(
        conn: Connection,
        boot_id: BootId,
        redactor: Redactor,
        limits: OutboxLimits,
    ) -> Result<Self, DbError> {
        let now = now_ms();
        let existing = conn
            .query_row(
                "SELECT instance_id, stream_id, generation, next_seq, acked_seq
                   FROM node_identity WHERE id = 1",
                [],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, i64>(2)?,
                        row.get::<_, i64>(3)?,
                        row.get::<_, i64>(4)?,
                    ))
                },
            )
            .optional()?;
        let (instance_id, stream, renew) = match existing {
            None => {
                let instance_id = InstanceId::new_random();
                let stream_id = StreamId::new_random();
                conn.execute(
                    "INSERT INTO node_identity (id, instance_id, stream_id, generation, created_at_ms,
                                                started_at_ms)
                     VALUES (1, ?1, ?2, 1, ?3, ?3)",
                    params![instance_id.to_string(), stream_id.to_string(), now],
                )?;
                let stream = StreamState {
                    stream_id,
                    generation: Generation::new(1),
                    next_seq: 1,
                    acked_seq: 0,
                };
                (instance_id, stream, false)
            }
            Some((instance, stream, generation, next_seq, acked_seq)) => {
                let instance_id = InstanceId::from_str(&instance).map_err(corrupt)?;
                let stream_id = StreamId::from_str(&stream).map_err(corrupt)?;
                let previous = u32::try_from(generation).map_err(corrupt)?;
                let (generation, renew) = match previous.checked_add(1) {
                    Some(next) => (next, false),
                    None => (previous, true),
                };
                conn.execute(
                    "UPDATE node_identity SET generation = ?1, started_at_ms = ?2, dropped_events = 0
                      WHERE id = 1",
                    params![generation, now],
                )?;
                let stream = StreamState {
                    stream_id,
                    generation: Generation::new(generation),
                    next_seq: to_u64(next_seq),
                    acked_seq: to_u64(acked_seq),
                };
                (instance_id, stream, renew)
            }
        };
        // Rows already in the outbox may have been sent by the previous run (the hub may
        // hold them unacknowledged): they are never rewritten under backlog pressure.
        let sent = stream.next_seq.saturating_sub(1);
        let bytes = to_u64(conn.query_row(
            "SELECT coalesce(sum(bytes), 0) FROM outbox WHERE stream_id = ?1",
            [stream.stream_id.to_string()],
            |row| row.get::<_, i64>(0),
        )?);
        let store = Self {
            inner: Mutex::new(Inner {
                conn,
                stream,
                max_sent: [sent; 3],
                bytes,
                disk_checked: None,
                dropped_events: 0,
                dropped_usage: HashMap::new(),
                commits: 0,
            }),
            instance_id,
            boot_id,
            redactor,
            limits,
            committed: Notify::new(),
        };
        if renew {
            store.start_new_stream()?;
        }
        store.purge_acked()?;
        Ok(store)
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The node's installation instance.
    pub fn instance_id(&self) -> InstanceId {
        self.instance_id
    }

    /// The marker the processes of the attempt with lease epoch `epoch` carry.
    pub fn marker(&self, epoch: LeaseEpoch) -> AttemptMarker {
        AttemptMarker::new(&self.instance_id.to_string(), epoch.get())
    }

    /// The machine's boot during this run.
    pub fn boot_id(&self) -> &BootId {
        &self.boot_id
    }

    /// The redactor every event is masked with.
    pub fn redactor(&self) -> &Redactor {
        &self.redactor
    }

    /// The current stream and generation.
    pub fn stream(&self) -> StreamIdentity {
        let inner = self.lock();
        StreamIdentity {
            stream_id: inner.stream.stream_id,
            generation: inner.stream.generation,
        }
    }

    /// Wakes when events were committed.
    pub fn committed(&self) -> &Notify {
        &self.committed
    }

    /// How many transactions committed events (for tests of batching).
    #[cfg(test)]
    pub fn commits(&self) -> u64 {
        self.lock().commits
    }

    /// What `authenticate` reports.
    pub fn position(&self) -> Result<Position, DbError> {
        let inner = self.lock();
        let (epoch, job, foreign): (Option<i64>, Option<i64>, Option<i64>) = inner.conn.query_row(
            "SELECT highest_lease_epoch, highest_job_id, foreign_lease_epoch
                   FROM node_identity WHERE id = 1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )?;
        let highest = inner.stream.next_seq.saturating_sub(1);
        Ok(Position {
            highest_seq: (highest > 0).then(|| Seq::new(highest)),
            acked_seq: (inner.stream.acked_seq > 0).then(|| Seq::new(inner.stream.acked_seq)),
            highest_lease_epoch: epoch.map(|e| LeaseEpoch::new(to_u64(e))),
            highest_job_id: job.map(|j| JobId::new(to_u64(j))),
            foreign_lease_epoch: foreign.map(|e| LeaseEpoch::new(to_u64(e))),
        })
    }

    /// Makes the records those of the registration the token `token_id` belongs to; called once
    /// at start, after recovery and before anything is sent. It is the same registration as
    /// before when the token is, when nothing was remembered yet, or when the node was and is
    /// the hub's own (`hubs_own`), whose token `qarig up` replaces at every start.
    ///
    /// Otherwise the node was registered anew, under another name or with another hub. What
    /// it held for the earlier registration can reach no one: that token is not used any more,
    /// and the new registration must not get it as its own. So a new stream starts, events not
    /// sent yet are dropped, ended attempts are no longer reported, and the highest job id and
    /// lease epoch are forgotten, which the hub would take for a sign that it lost state. The
    /// launch records stay, with the highest epoch among them: the hub must not use an epoch
    /// again that names an attempt here. Returns how many events were dropped, or `None` for
    /// the same registration.
    pub fn claim(&self, token_id: &str, hubs_own: bool) -> Result<Option<usize>, DbError> {
        let mut inner = self.lock();
        let (known, was_hubs_own): (Option<String>, bool) = inner.conn.query_row(
            "SELECT token_id, hubs_own FROM node_identity WHERE id = 1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        let same = match &known {
            None => true,
            Some(known) => known == token_id || (was_hubs_own && hubs_own),
        };
        if same {
            // `node run` with the token `up` wrote is still the hub's own node.
            let hubs_own = hubs_own || (was_hubs_own && known.as_deref() == Some(token_id));
            inner.conn.execute(
                "UPDATE node_identity SET token_id = ?1, hubs_own = ?2 WHERE id = 1",
                params![token_id, hubs_own],
            )?;
            return Ok(None);
        }
        let stream_id = StreamId::new_random();
        let generation = Generation::new(1);
        let tx = inner.conn.transaction()?;
        let dropped = tx.execute("DELETE FROM outbox", [])?;
        tx.execute(
            "UPDATE launches SET foreign_attempt = 1,
                    finished_seq = CASE WHEN finished_seq IS NULL THEN NULL ELSE 0 END",
            [],
        )?;
        tx.execute(
            "UPDATE node_identity
                SET token_id = ?1, hubs_own = ?2, stream_id = ?3, generation = ?4, next_seq = 1,
                    acked_seq = 0, last_hub_instance = NULL,
                    foreign_lease_epoch = nullif(max(coalesce(foreign_lease_epoch, 0),
                        coalesce(highest_lease_epoch, 0),
                        (SELECT coalesce(max(lease_epoch), 0) FROM launches)), 0),
                    highest_lease_epoch = NULL, highest_job_id = NULL
              WHERE id = 1",
            params![token_id, hubs_own, stream_id.to_string(), generation.get()],
        )?;
        tx.commit()?;
        inner.stream = StreamState {
            stream_id,
            generation,
            next_seq: 1,
            acked_seq: 0,
        };
        inner.max_sent = [0; 3];
        inner.bytes = 0;
        inner.dropped_usage.clear();
        Ok(Some(dropped))
    }

    /// Records the job id and lease epoch of a `start_job`, so that a hub that lost state
    /// never hands them out again.
    pub fn note_start_job(&self, job: JobId, epoch: LeaseEpoch) -> Result<(), DbError> {
        self.lock().conn.execute(
            "UPDATE node_identity
                SET highest_lease_epoch = max(coalesce(highest_lease_epoch, 0), ?1),
                    highest_job_id = max(coalesce(highest_job_id, 0), ?2)
              WHERE id = 1",
            params![to_i64(epoch.get()), to_i64(job.get())],
        )?;
        Ok(())
    }

    /// Records the hub instance seen in a verified `challenge`; returns the one seen
    /// before, if any.
    pub fn set_hub_instance(&self, hub: InstanceId) -> Result<Option<String>, DbError> {
        let inner = self.lock();
        let previous: Option<String> = inner.conn.query_row(
            "SELECT last_hub_instance FROM node_identity WHERE id = 1",
            [],
            |row| row.get(0),
        )?;
        inner.conn.execute(
            "UPDATE node_identity SET last_hub_instance = ?1 WHERE id = 1",
            [hub.to_string()],
        )?;
        Ok(previous)
    }

    /// Commits `events` (with new sequence numbers) and whatever `extra` writes, in one
    /// transaction. `extra` gets the assigned sequence numbers. Returns them with
    /// `extra`'s result.
    pub fn commit<T>(
        &self,
        events: Vec<NewEvent>,
        extra: impl FnOnce(&Transaction<'_>, &[Seq]) -> rusqlite::Result<T>,
    ) -> Result<(Vec<Seq>, T), DbError> {
        let prepared = events
            .into_iter()
            .map(|event| prepare(event, &self.redactor))
            .collect::<Result<Vec<_>, _>>()?;
        let count = prepared.len();
        let mut inner = self.lock();
        let Inner {
            conn,
            stream,
            dropped_events,
            commits,
            bytes,
            ..
        } = &mut *inner;
        let tx = conn.transaction()?;
        let added: u64 = prepared.iter().map(|e| e.json.len() as u64).sum();
        let mut seqs = Vec::with_capacity(count);
        let mut next = stream.next_seq;
        let mut dropped = 0;
        {
            let mut insert = tx.prepare_cached(
                "INSERT INTO outbox (stream_id, seq, generation, priority, kind, job, node_time_ms,
                                     boot_id, event_json, bytes, dropped, truncated)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
            )?;
            for event in &prepared {
                insert.execute(params![
                    stream.stream_id.to_string(),
                    to_i64(next),
                    stream.generation.get(),
                    event.priority as i64,
                    event.kind,
                    event.job.map(to_i64),
                    event.node_time_ms,
                    self.boot_id.as_str(),
                    event.json,
                    event.json.len() as i64,
                    event.dropped,
                    event.truncated,
                ])?;
                seqs.push(Seq::new(next));
                next += 1;
                dropped += u64::from(event.dropped);
            }
        }
        if count > 0 {
            tx.execute(
                "UPDATE node_identity SET next_seq = ?1, dropped_events = dropped_events + ?2
                  WHERE id = 1",
                params![to_i64(next), to_i64(dropped)],
            )?;
        }
        let result = extra(&tx, &seqs)?;
        tx.commit()?;
        stream.next_seq = next;
        *bytes += added;
        *dropped_events += dropped;
        if count > 0 {
            *commits += 1;
        }
        drop(inner);
        if count > 0 {
            // The events are committed: an error from here on must not say otherwise, or the
            // caller commits them again, or rejects a job the hub hears was accepted.
            if let Err(e) = self.enforce_backlog() {
                tracing::error!(error = %e, "cannot reduce the outbox; trying again with the next commit");
            }
            self.committed.notify_one();
        }
        Ok((seqs, result))
    }

    /// Commits events without other changes.
    pub fn append(&self, events: Vec<NewEvent>) -> Result<Vec<Seq>, DbError> {
        Ok(self.commit(events, |_, _| Ok(()))?.0)
    }

    /// Runs `f` on the connection (launch records and other small updates).
    pub fn with_conn<T>(
        &self,
        f: impl FnOnce(&Connection) -> rusqlite::Result<T>,
    ) -> Result<T, DbError> {
        Ok(f(&self.lock().conn)?)
    }

    /// Whether the backlog is over its limit or the disk under its watermark
    /// (`disk_low`, read once per enforcement).
    fn under_pressure(&self, bytes: u64, disk_low: bool) -> bool {
        (self.limits.max_bytes > 0 && bytes > self.limits.max_bytes) || disk_low
    }

    /// Whether the disk is under its watermark; a reading is reused for
    /// [`DISK_CHECK_INTERVAL`].
    fn disk_low(&self, inner: &mut Inner) -> bool {
        let now = std::time::Instant::now();
        if let Some((at, low)) = inner.disk_checked
            && now.duration_since(at) < DISK_CHECK_INTERVAL
        {
            return low;
        }
        let low = match &self.limits.disk_path {
            Some(path) if self.limits.min_free_disk > 0 => qarig_platform::free_disk_bytes(path)
                .is_ok_and(|free| free < self.limits.min_free_disk),
            _ => false,
        };
        inner.disk_checked = Some((now, low));
        low
    }

    /// Reduces the backlog while it is over its limit: telemetry rows become `dropped`
    /// markers first (oldest first), then output text is cut to a summary. Lifecycle rows
    /// and rows that may have been sent already are never rewritten.
    fn enforce_backlog(&self) -> Result<(), DbError> {
        let mut inner = self.lock();
        let stream = inner.stream.stream_id.to_string();
        let mut bytes = inner.bytes;
        let disk_low = self.disk_low(&mut inner);
        if !self.under_pressure(bytes, disk_low) {
            return Ok(());
        }
        let max_sent = inner.max_sent;
        let Inner {
            conn,
            dropped_events,
            dropped_usage,
            ..
        } = &mut *inner;
        let tx = conn.transaction()?;
        let mut dropped = 0u64;
        let mut usage = Vec::new();
        for priority in [1usize, 2] {
            let rows: Vec<(i64, String, i64)> = {
                let mut select = tx.prepare(
                    "SELECT seq, event_json, bytes FROM outbox
                      WHERE stream_id = ?1 AND priority = ?2 AND dropped = 0 AND truncated = 0
                        AND seq > ?3
                      ORDER BY seq",
                )?;
                select
                    .query_map(
                        params![stream, priority as i64, to_i64(max_sent[priority])],
                        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                    )?
                    .collect::<rusqlite::Result<_>>()?
            };
            for (seq, json, old_bytes) in rows {
                if !self.under_pressure(bytes, disk_low) {
                    break;
                }
                let mut value: Value = serde_json::from_str(&json).map_err(corrupt)?;
                let kind = value
                    .get("kind")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                let (new_json, is_dropped, is_truncated) = if priority == 1 {
                    (dropped_marker(&value, &kind, json.len())?, true, false)
                } else {
                    cut_strings(&mut value, SUMMARY_BYTES);
                    mark_truncated(&mut value, &kind);
                    (value.to_string(), false, true)
                };
                tx.execute(
                    "UPDATE outbox SET event_json = ?1, bytes = ?2, dropped = ?3, truncated = ?4
                      WHERE stream_id = ?5 AND seq = ?6",
                    params![
                        new_json,
                        new_json.len() as i64,
                        is_dropped,
                        is_truncated,
                        stream,
                        seq
                    ],
                )?;
                bytes = bytes.saturating_sub(to_u64(old_bytes)) + new_json.len() as u64;
                dropped += u64::from(is_dropped);
                if is_dropped && kind == "usage" {
                    let epoch = value.get("leaseEpoch").and_then(Value::as_u64);
                    let source = value
                        .pointer("/record/source")
                        .and_then(Value::as_str)
                        .map(str::to_owned);
                    if let (Some(epoch), Some(source)) = (epoch, source) {
                        usage.push((epoch, source));
                    }
                }
            }
        }
        if dropped > 0 {
            tx.execute(
                "UPDATE node_identity SET dropped_events = dropped_events + ?1 WHERE id = 1",
                [to_i64(dropped)],
            )?;
        }
        tx.commit()?;
        *dropped_events += dropped;
        for key in usage {
            *dropped_usage.entry(key).or_default() += 1;
        }
        inner.bytes = bytes;
        if dropped > 0 {
            tracing::warn!(
                dropped,
                "outbox over its limit: telemetry replaced by markers"
            );
        }
        Ok(())
    }

    /// How many `usage` events of `source` for the attempt with lease epoch `epoch` were
    /// replaced by `dropped` markers under backlog pressure so far; the count starts again
    /// from zero.
    pub fn take_dropped_usage(&self, epoch: LeaseEpoch, source: UsageSource) -> u64 {
        let Some(source) = serde_json::to_value(source)
            .ok()
            .and_then(|v| v.as_str().map(str::to_owned))
        else {
            return 0;
        };
        self.lock()
            .dropped_usage
            .remove(&(epoch.get(), source))
            .unwrap_or(0)
    }

    /// A cursor that resends every event after `last_acked` (the hub's `lastAckedSeq`).
    pub fn cursor(&self, last_acked: Option<Seq>) -> SendCursor {
        let inner = self.lock();
        SendCursor::new(
            inner.stream.stream_id,
            last_acked.map_or(0, Seq::get).max(inner.stream.acked_seq),
        )
    }

    /// The next `event_batch` to send after `cursor`, lifecycle first, filled up to
    /// [`MAX_EVENTS_PER_BATCH`] events and the frame limit; `None` when everything was
    /// sent. Advances the cursor.
    ///
    /// A `job_finished` is held back (with the lifecycle events after it) until every
    /// earlier event of its job has been sent on this cursor: the hub applies frames in
    /// order and finishes the job, waking waiters, when it applies `job_finished`, so the
    /// job's steps and totals (its final message, its tokens) must be in by then.
    pub fn next_batch(&self, cursor: &mut SendCursor) -> Result<Option<EventBatch>, DbError> {
        let mut inner = self.lock();
        if cursor.stream_id != inner.stream.stream_id {
            *cursor = SendCursor::new(inner.stream.stream_id, inner.stream.acked_seq);
        }
        let stream = inner.stream.stream_id;
        let generation = inner.stream.generation;
        let mut events = Vec::new();
        let budget = MAX_FRAME_BYTES - FRAME_OVERHEAD;
        let mut size = 0;
        let mut full = false;
        for priority in 0..3 {
            if full || events.len() >= MAX_EVENTS_PER_BATCH {
                break;
            }
            let remaining = MAX_EVENTS_PER_BATCH - events.len();
            let rows: Vec<(OutboxRow, String, Option<i64>)> = {
                let mut select = inner.conn.prepare_cached(
                    "SELECT seq, node_time_ms, boot_id, event_json, moved_from_stream_id,
                            moved_from_seq, kind, job
                       FROM outbox
                      WHERE stream_id = ?1 AND priority = ?2 AND seq > ?3
                      ORDER BY seq LIMIT ?4",
                )?;
                select
                    .query_map(
                        params![
                            stream.to_string(),
                            priority as i64,
                            to_i64(cursor.after[priority]),
                            remaining as i64
                        ],
                        |row| {
                            Ok((
                                (
                                    row.get(0)?,
                                    row.get(1)?,
                                    row.get(2)?,
                                    row.get(3)?,
                                    row.get(4)?,
                                    row.get(5)?,
                                ),
                                row.get(6)?,
                                row.get(7)?,
                            ))
                        },
                    )?
                    .collect::<rusqlite::Result<_>>()?
            };
            for ((seq, node_time_ms, boot_id, json, moved_stream, moved_seq), kind, job) in rows {
                if kind == "job_finished"
                    && let Some(job) = job
                    && unsent_before(&inner.conn, &stream, job, seq, cursor)?
                {
                    break;
                }
                let moved_from = match (moved_stream, moved_seq) {
                    (Some(stream_id), Some(seq)) => Some(StreamPosition {
                        stream_id: StreamId::from_str(&stream_id).map_err(corrupt)?,
                        seq: Seq::new(to_u64(seq)),
                    }),
                    _ => None,
                };
                let envelope = EventEnvelope {
                    seq: Seq::new(to_u64(seq)),
                    node_time: Timestamp::from_unix_millis(node_time_ms).map_err(corrupt)?,
                    boot_id: BootId::new(boot_id),
                    moved_from,
                    event: serde_json::from_str(&json).map_err(corrupt)?,
                };
                let len = serde_json::to_string(&envelope).map_err(corrupt)?.len() + 1;
                if !events.is_empty() && size + len > budget {
                    full = true;
                    break;
                }
                size += len;
                cursor.after[priority] = to_u64(seq);
                events.push(envelope);
            }
        }
        for (sent, after) in inner.max_sent.iter_mut().zip(cursor.after) {
            *sent = (*sent).max(after);
        }
        if events.is_empty() {
            return Ok(None);
        }
        Ok(Some(EventBatch {
            stream_id: stream,
            generation,
            events,
        }))
    }

    /// Applies an `ack`: ignored for another stream or generation and beyond the highest
    /// sequence number; otherwise the position moves to `uptoSeq` and the acknowledged
    /// rows are deleted in chunks.
    pub fn ack(&self, ack: &Ack) -> Result<AckOutcome, DbError> {
        {
            let inner = self.lock();
            if ack.stream_id != inner.stream.stream_id || ack.generation != inner.stream.generation
            {
                return Ok(AckOutcome::Ignored);
            }
        }
        self.acknowledge(ack.upto_seq.get())
    }

    /// Applies `welcome.lastAckedSeq`: the hub has committed everything up to it, which is
    /// as good as an acknowledgement.
    pub fn welcome(&self, last_acked: Option<Seq>) -> Result<AckOutcome, DbError> {
        match last_acked {
            Some(seq) => self.acknowledge(seq.get()),
            None => Ok(AckOutcome::Unchanged),
        }
    }

    fn acknowledge(&self, upto: u64) -> Result<AckOutcome, DbError> {
        {
            let mut inner = self.lock();
            if upto >= inner.stream.next_seq {
                return Ok(AckOutcome::Ignored);
            }
            if upto <= inner.stream.acked_seq {
                return Ok(AckOutcome::Unchanged);
            }
            inner.conn.execute(
                "UPDATE node_identity SET acked_seq = ?1 WHERE id = 1",
                [to_i64(upto)],
            )?;
            inner.stream.acked_seq = upto;
        }
        let deleted = self.purge_acked()?;
        Ok(AckOutcome::Acked { upto, deleted })
    }

    /// Deletes acknowledged rows, at most [`DELETE_CHUNK`] per transaction, releasing the
    /// lock between chunks.
    fn purge_acked(&self) -> Result<usize, DbError> {
        let mut total = 0;
        loop {
            let mut inner = self.lock();
            let freed: Vec<i64> = {
                let mut delete = inner.conn.prepare_cached(
                    "DELETE FROM outbox WHERE stream_id = ?1 AND seq IN (
                         SELECT seq FROM outbox WHERE stream_id = ?1 AND seq <= ?2 ORDER BY seq LIMIT ?3)
                     RETURNING bytes",
                )?;
                delete
                    .query_map(
                        params![
                            inner.stream.stream_id.to_string(),
                            to_i64(inner.stream.acked_seq),
                            DELETE_CHUNK as i64
                        ],
                        |row| row.get(0),
                    )?
                    .collect::<rusqlite::Result<_>>()?
            };
            let deleted = freed.len();
            inner.bytes = inner
                .bytes
                .saturating_sub(freed.iter().map(|b| to_u64(*b)).sum::<u64>());
            drop(inner);
            total += deleted;
            if deleted < DELETE_CHUNK {
                return Ok(total);
            }
        }
    }

    /// Starts a new stream (after `stale_stream` or `stale_generation`): new stream id,
    /// generation 1, and every event still in the outbox moved to it with new sequence
    /// numbers and its original position in `movedFrom`.
    pub fn start_new_stream(&self) -> Result<StreamIdentity, DbError> {
        let mut inner = self.lock();
        let old = inner.stream.stream_id.to_string();
        let new_stream = StreamId::new_random();
        let new = new_stream.to_string();
        let generation = Generation::new(1);
        let tx = inner.conn.transaction()?;
        let rows: Vec<(i64, Option<String>, Option<i64>)> = {
            let mut select = tx.prepare(
                "SELECT seq, moved_from_stream_id, moved_from_seq FROM outbox
                  WHERE stream_id = ?1 ORDER BY seq",
            )?;
            select
                .query_map([&old], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
                .collect::<rusqlite::Result<_>>()?
        };
        let mut next = 1i64;
        for (seq, moved_stream, moved_seq) in &rows {
            let (from_stream, from_seq) = match (moved_stream, moved_seq) {
                (Some(stream), Some(seq)) => (stream.clone(), *seq),
                _ => (old.clone(), *seq),
            };
            tx.execute(
                "INSERT INTO outbox (stream_id, seq, generation, priority, kind, job, node_time_ms,
                                     boot_id, event_json, bytes, dropped, truncated,
                                     moved_from_stream_id, moved_from_seq)
                 SELECT ?1, ?2, ?3, priority, kind, job, node_time_ms, boot_id, event_json, bytes,
                        dropped, truncated, ?4, ?5
                   FROM outbox WHERE stream_id = ?6 AND seq = ?7",
                params![new, next, generation.get(), from_stream, from_seq, old, seq],
            )?;
            tx.execute(
                "UPDATE launches SET finished_seq = ?1 WHERE finished_seq = ?2 AND state IN ('ended', 'lost')",
                params![-next, seq],
            )?;
            next += 1;
        }
        // Launch records whose `job_finished` was acknowledged in the old stream are done;
        // the moved ones were marked negative above to keep old and new numbers apart.
        tx.execute(
            "UPDATE launches SET finished_seq = 0 WHERE finished_seq > 0",
            [],
        )?;
        tx.execute(
            "UPDATE launches SET finished_seq = -finished_seq WHERE finished_seq < 0",
            [],
        )?;
        tx.execute("DELETE FROM outbox WHERE stream_id = ?1", [&old])?;
        tx.execute(
            "UPDATE node_identity SET stream_id = ?1, generation = ?2, next_seq = ?3, acked_seq = 0
              WHERE id = 1",
            params![new, generation.get(), next],
        )?;
        tx.commit()?;
        inner.stream = StreamState {
            stream_id: new_stream,
            generation,
            next_seq: to_u64(next),
            acked_seq: 0,
        };
        inner.max_sent = [0; 3];
        drop(inner);
        tracing::info!(stream = %new_stream, moved = rows.len(), "started a new event stream");
        self.committed.notify_one();
        Ok(StreamIdentity {
            stream_id: new_stream,
            generation,
        })
    }

    /// The backlog, for heartbeats.
    pub fn stats(&self) -> Result<OutboxStats, DbError> {
        let inner = self.lock();
        let (count, oldest): (i64, Option<i64>) = inner.conn.query_row(
            "SELECT count(*), min(node_time_ms) FROM outbox WHERE stream_id = ?1",
            [inner.stream.stream_id.to_string()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        Ok(OutboxStats {
            pending_events: to_u64(count),
            pending_bytes: inner.bytes,
            oldest_pending: oldest.and_then(|ms| Timestamp::from_unix_millis(ms).ok()),
            dropped_events: inner.dropped_events,
        })
    }

    /// The acknowledgement position of the current stream.
    pub fn acked_seq(&self) -> u64 {
        self.lock().stream.acked_seq
    }

    /// The launch record of an attempt.
    pub fn launch(&self, epoch: LeaseEpoch) -> Result<Option<LaunchRow>, DbError> {
        let inner = self.lock();
        let row = inner
            .conn
            .query_row(
                &format!("{LAUNCH_SELECT} WHERE lease_epoch = ?1"),
                [to_i64(epoch.get())],
                launch_row,
            )
            .optional()?;
        Ok(row)
    }

    /// Launch records in `launching`, `running` or `stopping`: after a crash, attempts
    /// whose end was never recorded.
    pub fn open_launches(&self) -> Result<Vec<LaunchRow>, DbError> {
        self.launches_where("state IN ('launching', 'running', 'stopping') ORDER BY lease_epoch")
    }

    /// Ended attempts whose process tree the node could not end.
    pub fn left_running(&self) -> Result<Vec<LaunchRow>, DbError> {
        self.launches_where("ended_at_ms IS NOT NULL AND tree_gone = 0 ORDER BY lease_epoch")
    }

    /// Ended attempts whose `job_finished` the hub has not acknowledged yet.
    pub fn unacknowledged_ends(&self) -> Result<Vec<LaunchRow>, DbError> {
        let acked = self.acked_seq();
        self.launches_where(&format!(
            "state IN ('ended', 'lost') AND finished_seq > {acked} ORDER BY lease_epoch"
        ))
    }

    fn launches_where(&self, condition: &str) -> Result<Vec<LaunchRow>, DbError> {
        let inner = self.lock();
        let mut select = inner
            .conn
            .prepare(&format!("{LAUNCH_SELECT} WHERE {condition}"))?;
        let rows = select
            .query_map([], launch_row)?
            .collect::<rusqlite::Result<_>>()?;
        Ok(rows)
    }

    /// The highest lease epoch the node knows for `job`.
    pub fn highest_epoch_of_job(&self, job: JobId) -> Result<Option<u64>, DbError> {
        let inner = self.lock();
        let epoch: Option<i64> = inner.conn.query_row(
            "SELECT max(lease_epoch) FROM launches WHERE job = ?1",
            [to_i64(job.get())],
            |row| row.get(0),
        )?;
        Ok(epoch.map(to_u64))
    }
}

/// `seq`, `node_time_ms`, `boot_id`, `event_json`, `moved_from_stream_id`,
/// `moved_from_seq` of an outbox row.
type OutboxRow = (i64, i64, String, String, Option<String>, Option<i64>);

/// Whether telemetry or output of `job` committed before `seq` has not been sent on
/// `cursor` yet.
fn unsent_before(
    conn: &Connection,
    stream: &StreamId,
    job: i64,
    seq: i64,
    cursor: &SendCursor,
) -> Result<bool, DbError> {
    let mut select = conn.prepare_cached(
        "SELECT EXISTS (SELECT 1 FROM outbox
                         WHERE stream_id = ?1 AND seq > ?2 AND seq < ?3 AND job = ?4
                           AND ((priority = 1 AND seq > ?5) OR (priority = 2 AND seq > ?6)))",
    )?;
    let after = cursor.after[1].min(cursor.after[2]);
    let exists: bool = select.query_row(
        params![
            stream.to_string(),
            to_i64(after),
            seq,
            job,
            to_i64(cursor.after[1]),
            to_i64(cursor.after[2])
        ],
        |row| row.get(0),
    )?;
    Ok(exists)
}

const LAUNCH_SELECT: &str = "SELECT lease_epoch, job, attempt, state, boot_id, marker, pid,
                                    process_start_time, session_id, stop_requested,
                                    resources_json, finished_json, job_key
                               FROM launches";

fn launch_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<LaunchRow> {
    let resources: String = row.get(10)?;
    Ok(LaunchRow {
        lease_epoch: to_u64(row.get(0)?),
        job: to_u64(row.get(1)?),
        attempt: u32::try_from(row.get::<_, i64>(2)?).unwrap_or(u32::MAX),
        job_key: row
            .get::<_, Option<String>>(12)?
            .and_then(|key| key.parse().ok()),
        state: row.get(3)?,
        boot_id: row.get(4)?,
        marker: row.get(5)?,
        pid: row
            .get::<_, Option<i64>>(6)?
            .and_then(|p| u32::try_from(p).ok()),
        process_start_time: row.get::<_, Option<i64>>(7)?.map(to_u64),
        session_id: row.get(8)?,
        stop_requested: row.get(9)?,
        resources: serde_json::from_str(&resources).unwrap_or_default(),
        finished_json: row.get(11)?,
    })
}

/// An event ready for the outbox.
struct Prepared {
    priority: usize,
    kind: String,
    job: Option<u64>,
    node_time_ms: i64,
    json: String,
    dropped: bool,
    truncated: bool,
}

/// Masks known secrets in every string and key, then fits the event to
/// [`MAX_EVENT_BYTES`]: output is cut step by step (and dropped if that is not enough),
/// telemetry becomes a `dropped` marker, lifecycle free text is cut.
fn prepare(mut event: NewEvent, redactor: &Redactor) -> Result<Prepared, DbError> {
    if let NodeEvent::Known(KnownEvent::SessionInfo(info)) = &mut event.event {
        info.limit_fingerprint_json();
    }
    let class = event.event.class();
    let priority = priority(class);
    let mut kind = event.event.kind().to_owned();
    let mut value = serde_json::to_value(&event.event).map_err(corrupt)?;
    redactor.redact_json(&mut value);
    let job = value.get("job").and_then(Value::as_u64);
    let mut json = value.to_string();
    let mut dropped = false;
    let mut truncated = false;
    let fits = |json: &str| json.len() + ENVELOPE_OVERHEAD <= MAX_EVENT_BYTES;
    if !fits(&json) {
        let original = json.len();
        if class == EventClass::Telemetry {
            json = dropped_marker(&value, &kind, original)?;
            dropped = true;
        } else {
            for limit in CUT_STEPS {
                cut_strings(&mut value, limit);
                mark_truncated(&mut value, &kind);
                json = value.to_string();
                truncated = true;
                if fits(&json) {
                    break;
                }
            }
            if !fits(&json) {
                if class == EventClass::Output {
                    json = dropped_marker(&value, &kind, original)?;
                    dropped = true;
                    truncated = false;
                } else {
                    tracing::error!(
                        kind,
                        bytes = json.len(),
                        "a lifecycle event exceeds the event limit"
                    );
                }
            }
        }
        if dropped {
            kind = "dropped".to_owned();
        }
    }
    Ok(Prepared {
        priority,
        kind,
        job,
        node_time_ms: i64::try_from(event.node_time.unix_millis()).unwrap_or(i64::MAX),
        json,
        dropped,
        truncated,
    })
}

/// A `dropped` marker for an event (its job, attempt and lease epoch, if it has them).
fn dropped_marker(value: &Value, kind: &str, original_bytes: usize) -> Result<String, DbError> {
    let attempt = value
        .get("attempt")
        .or_else(|| value.get("step").and_then(|step| step.get("attempt")))
        .and_then(Value::as_u64)
        .and_then(|a| u32::try_from(a).ok());
    let marker = KnownEvent::Dropped(DroppedEvent {
        original_kind: kind.to_owned(),
        original_bytes: original_bytes as u64,
        job: value.get("job").and_then(Value::as_u64).map(JobId::new),
        attempt: attempt.map(Into::into),
        lease_epoch: value
            .get("leaseEpoch")
            .and_then(Value::as_u64)
            .map(LeaseEpoch::new),
    });
    serde_json::to_string(&marker).map_err(corrupt)
}

/// Cuts every string longer than `max` bytes.
fn cut_strings(value: &mut Value, max: usize) {
    match value {
        Value::String(text) => {
            let (kept, cut) = truncate_text(text, max);
            if cut {
                *text = kept.to_owned();
            }
        }
        Value::Array(items) => items.iter_mut().for_each(|item| cut_strings(item, max)),
        Value::Object(map) => map.values_mut().for_each(|item| cut_strings(item, max)),
        _ => {}
    }
}

/// Sets the event's `truncated` flag (a step's is inside `step`).
fn mark_truncated(value: &mut Value, kind: &str) {
    let target = if kind == "step" {
        value.get_mut("step")
    } else {
        Some(value)
    };
    if let Some(Value::Object(map)) = target {
        map.insert("truncated".to_owned(), Value::Bool(true));
    }
}

#[cfg(test)]
mod tests;
