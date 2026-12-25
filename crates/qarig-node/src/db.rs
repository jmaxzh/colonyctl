//! The node's SQLite database: identity, outbox, launch records, job directories and
//! worktrees.
//!
//! The version is `PRAGMA user_version`; migrations are numbered SQL files in
//! `migrations/`, each applied in its own transaction together with the version bump.
//!
//! The database runs in WAL mode with `synchronous = FULL`. Spike S2 measured batch
//! commits of 1.6-34 ms (p99) on the default data directory with this setting and lost
//! no acknowledged event in 100 hard kills; `NORMAL` would lose committed events on
//! power loss, after the node may already have reported them as durable.

use std::path::Path;
use std::time::Duration;

use rusqlite::Connection;

/// The database file's name in the node's data directory.
pub const DB_FILE_NAME: &str = "node.db";

/// The migrations in order; migration `i` (0-based) brings the schema to version `i + 1`.
pub const MIGRATIONS: &[&str] = &[
    include_str!("../migrations/0001_init.sql"),
    include_str!("../migrations/0002_finished_event.sql"),
    include_str!("../migrations/0003_m2.sql"),
    include_str!("../migrations/0004_checks.sql"),
    include_str!("../migrations/0005_messages.sql"),
];

/// The schema version this build writes and reads.
pub const SCHEMA_VERSION: u32 = MIGRATIONS.len() as u32;

/// How long a connection waits for a lock held by another connection.
const BUSY_TIMEOUT: Duration = Duration::from_secs(5);

/// Errors when opening or migrating the database.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum DbError {
    /// SQLite reported an error.
    #[error("database error: {0}")]
    Sqlite(#[from] rusqlite::Error),
    /// The database was written by a newer qarig.
    #[error("the database has schema version {found}, newer than {supported}; upgrade qarig")]
    TooNew {
        /// The database's version.
        found: u32,
        /// The newest version this build knows.
        supported: u32,
    },
    /// WAL mode could not be enabled.
    #[error("cannot enable WAL mode (journal mode is `{0}`)")]
    NoWal(String),
    /// A stored value cannot be read (for example an event that is not valid JSON).
    #[error("the node database holds an invalid value: {0}")]
    Corrupt(String),
}

impl DbError {
    /// Whether the same write may succeed later: the disk is full, an I/O error, the
    /// database is busy or locked, or memory ran out. Writes that must not be lost are
    /// retried on these; other errors would fail again the same way.
    pub fn is_transient(&self) -> bool {
        use rusqlite::ErrorCode;
        matches!(
            self,
            Self::Sqlite(rusqlite::Error::SqliteFailure(e, _))
                if matches!(
                    e.code,
                    ErrorCode::DiskFull
                        | ErrorCode::SystemIoFailure
                        | ErrorCode::DatabaseBusy
                        | ErrorCode::DatabaseLocked
                        | ErrorCode::OutOfMemory
                        | ErrorCode::CannotOpen
                )
        )
    }
}

/// The pause before retrying a write that failed with a transient error, after `failures`
/// failures: from 100 ms, doubling, at most 30 s.
pub(crate) fn retry_delay(failures: u32) -> std::time::Duration {
    let ms = 100u64.saturating_mul(1u64 << failures.min(9));
    std::time::Duration::from_millis(ms.min(30_000))
}

/// Opens (creating if needed) the database at `path`, configures it and applies pending
/// migrations.
pub fn open(path: &Path) -> Result<Connection, DbError> {
    let mut conn = Connection::open(path)?;
    configure(&conn)?;
    let mode: String =
        conn.pragma_update_and_check(None, "journal_mode", "WAL", |row| row.get(0))?;
    if !mode.eq_ignore_ascii_case("wal") {
        return Err(DbError::NoWal(mode));
    }
    migrate(&mut conn)?;
    Ok(conn)
}

/// Opens a migrated in-memory database (for tests).
pub fn open_in_memory() -> Result<Connection, DbError> {
    let mut conn = Connection::open_in_memory()?;
    configure(&conn)?;
    migrate(&mut conn)?;
    Ok(conn)
}

/// Per-connection settings: foreign keys on, `synchronous = FULL`, a busy timeout.
pub fn configure(conn: &Connection) -> Result<(), DbError> {
    conn.pragma_update(None, "foreign_keys", true)?;
    conn.pragma_update(None, "synchronous", "FULL")?;
    conn.busy_timeout(BUSY_TIMEOUT)?;
    Ok(())
}

/// The database's schema version (`PRAGMA user_version`).
pub fn schema_version(conn: &Connection) -> Result<u32, DbError> {
    Ok(conn.pragma_query_value(None, "user_version", |row| row.get(0))?)
}

/// Applies every migration newer than the database's version, each in its own
/// transaction. Returns the resulting version.
pub fn migrate(conn: &mut Connection) -> Result<u32, DbError> {
    let current = schema_version(conn)?;
    if current > SCHEMA_VERSION {
        return Err(DbError::TooNew {
            found: current,
            supported: SCHEMA_VERSION,
        });
    }
    for (index, sql) in MIGRATIONS.iter().enumerate().skip(current as usize) {
        let tx = conn.transaction()?;
        tx.execute_batch(sql)?;
        tx.pragma_update(None, "user_version", index as u32 + 1)?;
        tx.commit()?;
    }
    schema_version(conn)
}

#[cfg(test)]
mod tests {
    use rusqlite::params;

    use super::*;

    fn db() -> Connection {
        open_in_memory().unwrap_or_else(|e| panic!("{e}"))
    }

    #[test]
    fn applies_every_table_and_is_idempotent() {
        let mut conn = db();
        assert_eq!(schema_version(&conn).ok(), Some(SCHEMA_VERSION));
        for table in [
            "node_identity",
            "outbox",
            "launches",
            "job_dirs",
            "worktrees",
        ] {
            let strict: Option<i64> = conn
                .query_row(
                    "SELECT strict FROM pragma_table_list WHERE name = ?1",
                    [table],
                    |row| row.get(0),
                )
                .ok();
            assert_eq!(strict, Some(1), "table {table} missing or not STRICT");
        }
        assert_eq!(migrate(&mut conn).ok(), Some(SCHEMA_VERSION));
    }

    /// A database of schema 2 (M1b) keeps its job directories; what was uploaded before is
    /// known for the raw archive only.
    #[test]
    fn migrates_a_schema_2_database() {
        let mut conn = Connection::open_in_memory().unwrap_or_else(|e| panic!("{e}"));
        configure(&conn).unwrap_or_else(|e| panic!("{e}"));
        for sql in &MIGRATIONS[..2] {
            conn.execute_batch(sql).unwrap_or_else(|e| panic!("{e}"));
        }
        conn.pragma_update(None, "user_version", 2)
            .unwrap_or_else(|e| panic!("{e}"));
        conn.execute_batch(
            "INSERT INTO job_dirs (path, lease_epoch, job, attempt, created_at_ms, raw_archive_bytes,
                                   raw_archive_sha256)
                 VALUES ('jobs/1-1-1', 1, 1, 1, 1, 5, printf('%064d', 1)),
                        ('jobs/2-1-2', 2, 2, 1, 1, NULL, NULL);",
        )
        .unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(migrate(&mut conn).ok(), Some(SCHEMA_VERSION));
        assert_eq!(SCHEMA_VERSION, 5);
        let states: Vec<[String; 3]> = conn
            .prepare(
                "SELECT raw_output_state, transcript_state, otel_state FROM job_dirs ORDER BY job",
            )
            .and_then(|mut stmt| {
                stmt.query_map([], |r| Ok([r.get(0)?, r.get(1)?, r.get(2)?]))?
                    .collect()
            })
            .unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(
            states,
            [
                ["uploaded", "pending", "pending"],
                ["pending", "pending", "pending"]
            ]
        );
        assert!(
            conn.execute("UPDATE job_dirs SET otel_state = 'nothing'", [])
                .is_ok()
        );
        assert!(
            conn.execute("UPDATE job_dirs SET otel_state = 'gone'", [])
                .is_err()
        );
    }

    /// A worktree is recorded before it exists, with the git process that creates it, and
    /// is `ready` only with its commit.
    #[test]
    fn worktrees_are_recorded_through_their_states() {
        let conn = db();
        let exec = |sql: &str| conn.execute(sql, []);
        let create = "INSERT INTO worktrees (path, repo, lease_epoch, state, created_at_ms)
                      VALUES ('/wt/app-7-3', 'app', 3, 'creating', 1)";
        assert!(exec(create).is_ok());
        assert!(exec(create).is_err(), "the directory is another attempt's");
        assert!(
            exec("UPDATE worktrees SET git_pid = 42").is_err(),
            "a pid alone does not name a process"
        );
        assert!(
            exec("UPDATE worktrees SET git_pid = 42, git_start_time = 9, boot_id = 'b'").is_ok()
        );
        assert!(exec("UPDATE worktrees SET state = 'ready'").is_err());
        assert!(
            exec(
                "UPDATE worktrees SET state = 'ready', git_commit = 'c0ffee', ready_at_ms = 2,
                        git_pid = NULL, git_start_time = NULL"
            )
            .is_ok()
        );
        assert!(exec("UPDATE worktrees SET state = 'removing'").is_err());
        assert!(exec("UPDATE worktrees SET state = 'removing', removing_at_ms = 3").is_ok());
    }

    #[test]
    fn refuses_a_newer_schema() {
        let mut conn = db();
        conn.pragma_update(None, "user_version", SCHEMA_VERSION + 1)
            .unwrap_or_else(|e| panic!("{e}"));
        assert!(matches!(migrate(&mut conn), Err(DbError::TooNew { .. })));
    }

    #[test]
    fn file_database_uses_wal_and_full_sync() {
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let conn = open(&dir.path().join(DB_FILE_NAME)).unwrap_or_else(|e| panic!("{e}"));
        let mode: String = conn
            .pragma_query_value(None, "journal_mode", |row| row.get(0))
            .unwrap_or_default();
        let sync: i64 = conn
            .pragma_query_value(None, "synchronous", |row| row.get(0))
            .unwrap_or(-1);
        assert_eq!(mode, "wal");
        assert_eq!(sync, 2);
    }

    #[test]
    fn identity_is_a_single_row() {
        let conn = db();
        let insert =
            "INSERT INTO node_identity (id, instance_id, stream_id, generation, created_at_ms,
                                                 started_at_ms)
                      VALUES (?1, 'i', 's', 1, 1, 1)";
        assert!(conn.execute(insert, [1]).is_ok());
        assert!(conn.execute(insert, [2]).is_err());
    }

    #[test]
    fn outbox_order_and_lifecycle_never_dropped() {
        let conn = db();
        let insert =
            "INSERT INTO outbox (stream_id, seq, generation, priority, kind, node_time_ms, boot_id,
                                          event_json, bytes, dropped)
                      VALUES ('s', ?1, 1, ?2, 'k', 1, 'b', '{}', 2, ?3)";
        for (seq, priority) in [(1, 2), (2, 1), (3, 0), (4, 2), (5, 0)] {
            assert!(conn.execute(insert, params![seq, priority, 0]).is_ok());
        }
        assert!(
            conn.execute(insert, params![1, 2, 0]).is_err(),
            "seq reused"
        );
        assert!(
            conn.execute(insert, params![6, 0, 1]).is_err(),
            "lifecycle dropped"
        );
        let mut stmt = conn
            .prepare("SELECT seq FROM outbox WHERE stream_id = 's' ORDER BY priority, seq")
            .unwrap_or_else(|e| panic!("{e}"));
        let order: Vec<i64> = stmt
            .query_map([], |row| row.get(0))
            .and_then(Iterator::collect)
            .unwrap_or_default();
        assert_eq!(order, vec![3, 5, 2, 1, 4]);
    }

    #[test]
    fn launch_records_are_at_most_once() {
        let conn = db();
        let launch =
            "INSERT INTO launches (job, attempt, lease_epoch, task, runtime, state, boot_id, marker,
                                            accepted_at_ms)
                      VALUES (7, 1, ?1, 'cli:1', 'codex', 'launching', 'b', 'i-3', 1)";
        assert!(conn.execute(launch, [3]).is_ok());
        assert!(
            conn.execute(launch, [3]).is_err(),
            "same attempt launched twice"
        );
        // A hub restored from a backup may give out job 7, attempt 1 again, but never epoch 3.
        assert!(conn.execute(launch, [9]).is_ok());
        // An attempt stopped before it was accepted is recorded as ended, without acceptance.
        assert!(
            conn.execute(
                "INSERT INTO launches (job, attempt, lease_epoch, task, runtime, state, boot_id, marker,
                                       ended_at_ms, outcome, process_end)
                 VALUES (8, 1, 10, 'cli:1', 'codex', 'ended', 'b', 'i-10', 2, 'stopped', 'not_started')",
                []
            )
            .is_ok()
        );
        assert!(
            conn.execute(
                "INSERT INTO launches (job, attempt, lease_epoch, task, runtime, state, boot_id, marker)
                 VALUES (8, 2, 11, 'cli:1', 'codex', 'launching', 'b', 'i-11')",
                []
            )
            .is_err(),
            "a launching attempt was accepted"
        );
        // A pid always comes with its start time.
        assert!(
            conn.execute("UPDATE launches SET pid = 42 WHERE lease_epoch = 3", [])
                .is_err()
        );
        assert!(
            conn.execute(
                "UPDATE launches SET pid = 42, process_start_time = 133, state = 'running' WHERE lease_epoch = 3",
                []
            )
            .is_ok()
        );
        // An ended attempt has an end time and an outcome.
        assert!(
            conn.execute(
                "UPDATE launches SET state = 'lost' WHERE lease_epoch = 3",
                []
            )
            .is_err()
        );
        assert!(
            conn.execute(
                "UPDATE launches SET state = 'lost', outcome = 'lost', ended_at_ms = 9 WHERE lease_epoch = 3",
                []
            )
            .is_ok()
        );
    }
}
