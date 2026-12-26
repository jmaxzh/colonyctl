//! The hub's SQLite database: opening it and applying the schema migrations.
//!
//! The schema is a public contract, documented in `docs/data-model.md`. Its version is
//! `PRAGMA user_version`; migrations are numbered SQL files in `migrations/`, each
//! applied in its own transaction together with the version bump. Foreign keys are not
//! enforced while a migration runs, so that it can rebuild a table (SQLite cannot change
//! a `CHECK` in place); they are checked before it commits.
//!
//! The database runs in WAL mode with `synchronous = FULL`: the hub acknowledges node
//! events only after committing them, and nodes delete acknowledged events, so a
//! committed transaction must survive a power loss.

use std::path::Path;
use std::time::Duration;

use rusqlite::Connection;

/// The database file's name in the hub's data directory.
pub const DB_FILE_NAME: &str = "qarig.db";

/// The migrations in order; migration `i` (0-based) brings the schema to version `i + 1`.
pub const MIGRATIONS: &[&str] = &[
    include_str!("../migrations/0001_init.sql"),
    include_str!("../migrations/0002_m1b.sql"),
    include_str!("../migrations/0003_indexes.sql"),
    include_str!("../migrations/0004_m2.sql"),
    include_str!("../migrations/0005_checks.sql"),
    include_str!("../migrations/0006_messages.sql"),
    include_str!("../migrations/0007_files.sql"),
    include_str!("../migrations/0008_person_needed.sql"),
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
    /// A migration left rows that reference a missing row; it was rolled back.
    #[error("migration {version} leaves {rows} rows that reference a missing row")]
    BrokenReferences {
        /// The migration's version.
        version: u32,
        /// How many rows.
        rows: i64,
    },
    /// WAL mode could not be enabled.
    #[error("cannot enable WAL mode (journal mode is `{0}`)")]
    NoWal(String),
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
///
/// A migration may rebuild a table: create the new one, copy the rows, drop the old one,
/// rename the new one, and create its indexes and triggers again
/// (<https://www.sqlite.org/lang_altertable.html#otheralter>). With foreign keys on,
/// dropping the old table would delete every row that references it with `ON DELETE
/// CASCADE`, and they cannot be turned off inside a transaction, so they are off around
/// all of them. A migration that adds references to missing rows is rolled back; such rows
/// that were there before (left by a tool that does not enforce foreign keys) do not stop
/// the hub.
pub fn migrate(conn: &mut Connection) -> Result<u32, DbError> {
    apply(conn, MIGRATIONS)
}

fn apply(conn: &mut Connection, migrations: &[&str]) -> Result<u32, DbError> {
    let current = schema_version(conn)?;
    let supported = migrations.len() as u32;
    if current > supported {
        return Err(DbError::TooNew {
            found: current,
            supported,
        });
    }
    if current == supported {
        return Ok(current);
    }
    let enforced: bool = conn.pragma_query_value(None, "foreign_keys", |row| row.get(0))?;
    conn.pragma_update(None, "foreign_keys", false)?;
    let result = (current..supported)
        .zip(migrations.iter().skip(current as usize))
        .try_for_each(|(version, sql)| apply_one(conn, version + 1, sql));
    conn.pragma_update(None, "foreign_keys", enforced)?;
    result?;
    schema_version(conn)
}

/// Applies the migration to `version` in one transaction.
fn apply_one(conn: &mut Connection, version: u32, sql: &str) -> Result<(), DbError> {
    let broken = |conn: &Connection| {
        conn.query_row("SELECT count(*) FROM pragma_foreign_key_check", [], |row| {
            row.get::<_, i64>(0)
        })
    };
    let tx = conn.transaction()?;
    let before = broken(&tx)?;
    tx.execute_batch(sql)?;
    let rows = broken(&tx)? - before;
    if rows > 0 {
        return Err(DbError::BrokenReferences { version, rows });
    }
    tx.pragma_update(None, "user_version", version)?;
    tx.commit()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use rusqlite::params;

    use super::*;

    const TABLES: &[&str] = &[
        "hub_meta",
        "hub_counters",
        "nodes",
        "node_tokens",
        "node_snapshots",
        "node_streams",
        "node_events",
        "node_stream_gaps",
        "tasks",
        "agent_defs",
        "jobs",
        "client_requests",
        "attempts",
        "leases",
        "stop_requests",
        "job_checks",
        "check_results",
        "check_evidence",
        "check_reviews",
        "job_questions",
        "job_messages",
        "job_attention",
        "events",
        "blobs",
        "blob_uploads",
        "artifacts",
        "sessions",
        "turns",
        "steps",
        "usage_requests",
        "usage_totals",
        "usage_sources",
        "rate_limits",
        "otel_events",
        "evaluations",
        "cases",
        "experiments",
        "experiment_arms",
        "assignments",
        "price_book",
    ];

    fn db() -> Connection {
        open_in_memory().unwrap_or_else(|e| panic!("{e}"))
    }

    fn exec(conn: &Connection, sql: &str) -> rusqlite::Result<usize> {
        conn.execute(sql, [])
    }

    /// A node, a task, a definition, a job and its first attempt.
    fn seed(conn: &Connection) {
        conn.execute_batch(
            "INSERT INTO nodes (name, created_at_ms) VALUES ('win-laptop', 1);
             INSERT INTO node_streams (node, stream_id, highest_generation, created_at_ms, updated_at_ms)
                 VALUES ('win-laptop', 's1', 1, 1, 1);
             INSERT INTO tasks (id, created_at_ms) VALUES ('cli:1', 1);
             INSERT INTO agent_defs (hash, runtime, permissions, verdict_mode, definition_json, first_used_at_ms)
                 VALUES (printf('%064d', 1), 'codex', 'workspace-write', 'structured', '{}', 1);
             INSERT INTO jobs (id, task, title, agent, agent_def, runtime, prompt, workspace_json, requires_json,
                               state, queued_at_ms)
                 VALUES (1, 'cli:1', 'Login test', 'android-tester', printf('%064d', 1), 'codex', 'Test it.',
                         '{\"kind\":\"directory\",\"path\":\"/work\"}', '{}', 'queued', 1);
             INSERT INTO attempts (job, attempt, node, lease_epoch, phase, assigned_at_ms)
                 VALUES (1, 1, 'win-laptop', 1, 'assigned', 2);",
        )
        .unwrap_or_else(|e| panic!("{e}"));
    }

    #[test]
    fn applies_every_table_and_is_idempotent() {
        let mut conn = db();
        assert_eq!(schema_version(&conn).ok(), Some(SCHEMA_VERSION));
        for table in TABLES {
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
        let problems: i64 = conn
            .query_row("SELECT count(*) FROM pragma_foreign_key_check", [], |row| {
                row.get(0)
            })
            .unwrap_or(-1);
        assert_eq!(problems, 0);
    }

    /// A database of schema 1 (M1a) is migrated in place: rows stay, the new column is
    /// NULL, the new table exists and its constraints hold.
    #[test]
    fn migrates_a_schema_1_database() {
        let mut conn = Connection::open_in_memory().unwrap_or_else(|e| panic!("{e}"));
        configure(&conn).unwrap_or_else(|e| panic!("{e}"));
        conn.execute_batch(MIGRATIONS[0])
            .unwrap_or_else(|e| panic!("{e}"));
        conn.pragma_update(None, "user_version", 1)
            .unwrap_or_else(|e| panic!("{e}"));
        seed(&conn);
        conn.execute_batch(
            "INSERT INTO rate_limits (node, runtime, limit_id, node_observed_at_ms, received_at_ms)
                 VALUES ('win-laptop', 'codex', 'primary', 1, 1);",
        )
        .unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(migrate(&mut conn).ok(), Some(SCHEMA_VERSION));
        assert_eq!(SCHEMA_VERSION, 8);
        let status: Option<String> = conn
            .query_row("SELECT status FROM rate_limits", [], |row| row.get(0))
            .unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(status, None);
        assert!(exec(&conn, "UPDATE rate_limits SET status = 'allowed_warning'").is_ok());
        assert!(exec(&conn, "UPDATE rate_limits SET status = 'throttled'").is_err());
        assert!(exec(&conn, "UPDATE steps SET parent_call_id = 'call-1'").is_ok());
        let source =
            "INSERT INTO usage_sources (job, attempt, source, records, dropped, received_at_ms)
                      VALUES (1, ?1, ?2, 3, 0, 5)";
        assert!(conn.execute(source, params![1, "otel"]).is_ok());
        assert!(conn.execute(source, params![1, "otel"]).is_err());
        assert!(conn.execute(source, params![1, "telemetry"]).is_err());
        // Only attempts that exist.
        assert!(conn.execute(source, params![2, "codex_rollout"]).is_err());
    }

    /// A database of schema 3 (M1b) keeps every attempt and what refers to it, although
    /// migration 4 rebuilds `attempts`; the new columns are empty.
    #[test]
    fn migrates_a_schema_3_database() {
        let mut conn = Connection::open_in_memory().unwrap_or_else(|e| panic!("{e}"));
        configure(&conn).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(apply(&mut conn, &MIGRATIONS[..3]).ok(), Some(3));
        seed(&conn);
        conn.execute_batch(
            "UPDATE attempts SET phase = 'ended', outcome = 'completed', session_id = 's', pid = 4, process_start_time = 5,
                                 working_directory = '/work', duration_ms = 6, usage_reconciled = 1,
                                 quota_end_json = '[]', concurrent_jobs = 2;
             INSERT INTO attempts (job, attempt, node, lease_epoch, phase, reject_reason, assigned_at_ms)
                 VALUES (1, 2, 'win-laptop', 2, 'rejected', 'disk_full', 3);
             INSERT INTO leases (node, resource, job, attempt, lease_epoch, acquired_at_ms)
                 VALUES ('win-laptop', 'phone', 1, 1, 1, 3);
             INSERT INTO steps (job, attempt, seq, kind, node_time_ms, received_at_ms, parser_version, payload_json)
                 VALUES (1, 1, 1, 'message', 1, 1, 'test/1', '{}');
             INSERT INTO blobs (sha256, size, node, job, attempt, created_at_ms)
                 VALUES (printf('%064d', 2), 10, 'win-laptop', 1, 1, 4);",
        )
        .unwrap_or_else(|e| panic!("{e}"));
        // Every column of every row, by name, as text.
        let rows = |conn: &Connection| -> Vec<Vec<(String, String)>> {
            let mut stmt = conn
                .prepare("SELECT * FROM attempts ORDER BY attempt")
                .unwrap_or_else(|e| panic!("{e}"));
            let names: Vec<String> = stmt.column_names().map(str::to_owned).collect();
            stmt.query_map([], |row| {
                names
                    .iter()
                    .enumerate()
                    .map(|(i, name)| Ok((name.clone(), format!("{:?}", row.get_ref(i)?))))
                    .collect()
            })
            .and_then(Iterator::collect)
            .unwrap_or_else(|e| panic!("{e}"))
        };
        let before = rows(&conn);
        assert_eq!(migrate(&mut conn).ok(), Some(SCHEMA_VERSION));
        // Jobs from before get a key as well.
        let key: String = conn
            .query_row("SELECT job_key FROM jobs WHERE id = 1", [], |row| {
                row.get(0)
            })
            .unwrap_or_else(|e| panic!("{e}"));
        assert!(key.parse::<qarig_protocol::node::JobKey>().is_ok(), "{key}");
        let mut after = rows(&conn);
        for row in &mut after {
            for added in ["checks_json", "git_commit"] {
                assert_eq!(row.pop(), Some((added.to_owned(), "Null".to_owned())));
            }
        }
        assert_eq!(after, before);
        let kept: (i64, i64, i64, Option<i64>, Option<String>) = conn
            .query_row(
                "SELECT (SELECT count(*) FROM steps), (SELECT count(*) FROM leases),
                        (SELECT draining FROM nodes), (SELECT removed_at_ms FROM blobs),
                        (SELECT target_node FROM jobs)",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )
            .unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(kept, (1, 1, 0, None, None));
        assert!(
            exec(
                &conn,
                "UPDATE attempts SET reject_reason = 'repo_unavailable' WHERE attempt = 2"
            )
            .is_ok()
        );
        assert!(
            exec(
                &conn,
                "UPDATE attempts SET reject_reason = 'bored' WHERE attempt = 2"
            )
            .is_err()
        );
        // Only nodes the hub knows can be named.
        assert!(exec(&conn, "UPDATE jobs SET target_node = 'win-laptop'").is_ok());
        assert!(exec(&conn, "UPDATE jobs SET target_node = 'nobody'").is_err());
        // The budget of an upload reads an index, not every blob.
        for column in ["node", "job"] {
            let plan: String = conn
                .query_row(
                    &format!("EXPLAIN QUERY PLAN SELECT sum(size) FROM blobs WHERE {column} = ?1"),
                    [1],
                    |r| r.get(3),
                )
                .unwrap_or_default();
            assert!(plan.contains(&format!("blobs_{column}")), "{plan}");
        }
    }

    /// `attempts` with one more phase, rebuilt the way SQLite documents it (create, copy,
    /// drop, rename), as a migration that adds an enum value has to.
    fn rebuild_attempts(conn: &Connection) -> String {
        let table: String = conn
            .query_row(
                "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = 'attempts'",
                [],
                |row| row.get(0),
            )
            .unwrap_or_else(|e| panic!("{e}"));
        let indexes: String = conn
            .query_row(
                "SELECT group_concat(sql, ';') FROM sqlite_master
                  WHERE type = 'index' AND tbl_name = 'attempts' AND sql IS NOT NULL",
                [],
                |row| row.get(0),
            )
            .unwrap_or_else(|e| panic!("{e}"));
        let new = table
            // Quoted since migration 4 renamed it.
            .replacen("CREATE TABLE \"attempts\"", "CREATE TABLE attempts_new", 1)
            .replacen("'assigned',", "'assigned', 'paused',", 1);
        assert!(new.contains("attempts_new") && new.contains("'paused'"));
        format!(
            "{new};
             INSERT INTO attempts_new SELECT * FROM attempts;
             DROP TABLE attempts;
             ALTER TABLE attempts_new RENAME TO attempts;
             {indexes};"
        )
    }

    fn foreign_keys(conn: &Connection) -> bool {
        conn.pragma_query_value(None, "foreign_keys", |row| row.get(0))
            .unwrap_or_else(|e| panic!("{e}"))
    }

    /// Rows that reference a rebuilt table stay: dropping the old table must not delete
    /// them through `ON DELETE CASCADE`.
    #[test]
    fn a_migration_can_rebuild_a_referenced_table() {
        let mut conn = db();
        seed(&conn);
        let step = "INSERT INTO steps (job, attempt, seq, kind, node_time_ms, received_at_ms,
                                       parser_version, payload_json)
                    VALUES (?1, 1, 1, 'message', 1, 1, 'test/1', '{}')";
        assert!(conn.execute(step, [1]).is_ok());
        let rebuild = rebuild_attempts(&conn);
        let mut migrations = MIGRATIONS.to_vec();
        migrations.push(&rebuild);
        assert_eq!(apply(&mut conn, &migrations).ok(), Some(SCHEMA_VERSION + 1));
        let steps: i64 = conn
            .query_row("SELECT count(*) FROM steps", [], |row| row.get(0))
            .unwrap_or(-1);
        assert_eq!(steps, 1);
        assert!(exec(&conn, "UPDATE attempts SET phase = 'paused'").is_ok());
        // Foreign keys are enforced again, and against the new table.
        assert!(foreign_keys(&conn));
        assert!(conn.execute(step, [2]).is_err());
        assert!(exec(&conn, "DELETE FROM attempts").is_ok());
        let steps: i64 = conn
            .query_row("SELECT count(*) FROM steps", [], |row| row.get(0))
            .unwrap_or(-1);
        assert_eq!(steps, 0);
    }

    /// A reference that was broken before does not keep the hub from starting.
    #[test]
    fn a_migration_ignores_references_that_were_broken_before() {
        let mut conn = db();
        seed(&conn);
        assert!(conn.pragma_update(None, "foreign_keys", false).is_ok());
        assert!(exec(&conn, "DELETE FROM jobs").is_ok());
        assert!(conn.pragma_update(None, "foreign_keys", true).is_ok());
        let mut migrations = MIGRATIONS.to_vec();
        migrations.push("CREATE TABLE later (id INTEGER PRIMARY KEY) STRICT;");
        assert_eq!(apply(&mut conn, &migrations).ok(), Some(SCHEMA_VERSION + 1));
    }

    /// A migration that leaves a row without its parent is rolled back as a whole.
    #[test]
    fn a_migration_that_breaks_a_reference_is_refused() {
        let mut conn = db();
        seed(&conn);
        let mut migrations = MIGRATIONS.to_vec();
        migrations.push("DELETE FROM jobs;");
        let error = apply(&mut conn, &migrations);
        assert!(
            matches!(error, Err(DbError::BrokenReferences { version, .. }) if version == SCHEMA_VERSION + 1),
            "{error:?}"
        );
        assert_eq!(schema_version(&conn).ok(), Some(SCHEMA_VERSION));
        let jobs: i64 = conn
            .query_row("SELECT count(*) FROM jobs", [], |row| row.get(0))
            .unwrap_or(-1);
        assert_eq!(jobs, 1);
        assert!(foreign_keys(&conn));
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
    fn job_state_and_outcome_agree() {
        let conn = db();
        seed(&conn);
        assert!(exec(&conn, "UPDATE jobs SET state = 'finished' WHERE id = 1").is_err());
        assert!(
            exec(
                &conn,
                "UPDATE jobs SET state = 'finished', outcome = 'completed', finished_at_ms = 9 WHERE id = 1"
            )
            .is_ok()
        );
        assert!(exec(&conn, "UPDATE jobs SET outcome = 'exploded' WHERE id = 1").is_err());
        assert!(exec(&conn, "UPDATE jobs SET verdict = 'failed' WHERE id = 1").is_ok());
    }

    #[test]
    fn inbound_events_are_deduplicated_by_stream_and_seq() {
        let conn = db();
        seed(&conn);
        let insert =
            "INSERT INTO node_events (node, stream_id, seq, generation, kind, known, node_time_ms,
                                               boot_id, received_at_ms, applied, event_sha256, body_json)
                      VALUES ('win-laptop', 's1', ?1, ?2, 'notice', 1, 1, 'b', 1, 1, printf('%064d', ?1), '{}')
                      ON CONFLICT (node, stream_id, seq) DO NOTHING";
        assert_eq!(conn.execute(insert, params![1, 1]).ok(), Some(1));
        // The same event resent by a newer generation of the node program is ignored.
        assert_eq!(conn.execute(insert, params![1, 2]).ok(), Some(0));
        assert_eq!(conn.execute(insert, params![2, 2]).ok(), Some(1));
        // Unknown kinds must keep their body.
        assert!(
            exec(
                &conn,
                "INSERT INTO node_events (node, stream_id, seq, generation, kind, known, node_time_ms, boot_id,
                                          received_at_ms, applied, event_sha256)
                 VALUES ('win-laptop', 's1', 3, 2, 'future_kind', 0, 1, 'b', 1, 0, printf('%064d', 3))"
            )
            .is_err()
        );
        // An event that could not be read or applied is kept, unapplied, with its body and the error.
        let quarantined = "INSERT INTO node_events (node, stream_id, seq, generation, kind, known, node_time_ms,
                                                    boot_id, received_at_ms, applied, error, event_sha256,
                                                    body_json)
                           VALUES ('win-laptop', 's1', 4, 2, 'job_finished', 1, 1, 'b', 1, ?1, 'bad outcome',
                                   printf('%064d', 4), ?2)";
        assert!(conn.execute(quarantined, params![1, "{}"]).is_err());
        assert!(
            conn.execute(quarantined, params![0, None::<String>])
                .is_err()
        );
        assert!(conn.execute(quarantined, params![0, "{}"]).is_ok());
    }

    #[test]
    fn counters_start_at_one_and_epochs_are_unique_per_node() {
        let conn = db();
        seed(&conn);
        let next: i64 = conn
            .query_row(
                "SELECT next FROM hub_counters WHERE name = 'lease_epoch'",
                [],
                |row| row.get(0),
            )
            .unwrap_or(0);
        assert_eq!(next, 1);
        conn.execute_batch(
            "INSERT INTO nodes (name, created_at_ms) VALUES ('mac-mini', 1);
             INSERT INTO jobs (id, task, title, agent, agent_def, runtime, prompt, workspace_json, requires_json,
                               state, queued_at_ms)
                 VALUES (2, 'cli:1', 'Second', 'android-tester', printf('%064d', 1), 'codex', 'x', '{}', '{}',
                         'queued', 1);",
        )
        .unwrap_or_else(|e| panic!("{e}"));
        let attempt =
            "INSERT INTO attempts (job, attempt, node, lease_epoch, phase, assigned_at_ms)
                       VALUES (2, ?1, ?2, 1, 'assigned', 2)";
        // Epoch 1 is taken on win-laptop (by job 1), but another node may still report it.
        assert!(conn.execute(attempt, params![1, "win-laptop"]).is_err());
        assert!(conn.execute(attempt, params![1, "mac-mini"]).is_ok());
    }

    #[test]
    fn a_late_node_report_does_not_replace_the_hubs_decision() {
        let conn = db();
        seed(&conn);
        assert!(exec(&conn, "UPDATE attempts SET phase = 'lost' WHERE job = 1").is_err());
        assert!(
            exec(
                &conn,
                "UPDATE attempts SET phase = 'lost', outcome = 'lost', ended_at_ms = 5 WHERE job = 1"
            )
            .is_ok()
        );
        // The node comes back and reports how it really ended; the hub's decision stays.
        assert!(
            exec(
                &conn,
                "UPDATE attempts SET node_outcome = 'completed' WHERE job = 1"
            )
            .is_ok()
        );
        let (outcome, node_outcome): (String, String) = conn
            .query_row(
                "SELECT outcome, node_outcome FROM attempts WHERE job = 1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap_or_default();
        assert_eq!(
            (outcome.as_str(), node_outcome.as_str()),
            ("lost", "completed")
        );
    }

    #[test]
    fn a_resource_has_at_most_one_held_lease() {
        let conn = db();
        seed(&conn);
        conn.execute_batch(
            "INSERT INTO jobs (id, task, title, agent, agent_def, runtime, prompt, workspace_json, requires_json,
                               state, queued_at_ms)
                 VALUES (2, 'cli:1', 'Second', 'android-tester', printf('%064d', 1), 'codex', 'x', '{}', '{}',
                         'queued', 1);
             INSERT INTO attempts (job, attempt, node, lease_epoch, phase, assigned_at_ms)
                 VALUES (2, 1, 'win-laptop', 2, 'assigned', 2);",
        )
        .unwrap_or_else(|e| panic!("{e}"));
        let lease = "INSERT INTO leases (node, resource, job, attempt, lease_epoch, acquired_at_ms)
                     VALUES ('win-laptop', 'phone', ?1, 1, ?1, 3)";
        assert!(conn.execute(lease, [1]).is_ok());
        assert!(conn.execute(lease, [2]).is_err());
        assert!(
            exec(
                &conn,
                "UPDATE leases SET released_at_ms = 4, release_reason = 'finished' WHERE job = 1"
            )
            .is_ok()
        );
        assert!(conn.execute(lease, [2]).is_ok());
    }

    #[test]
    fn append_only_tables_and_price_ranges() {
        let conn = db();
        seed(&conn);
        assert!(exec(&conn, "UPDATE agent_defs SET model = 'x'").is_err());
        assert!(
            exec(
                &conn,
                "INSERT INTO evaluations (job, evaluator_kind, evaluator, rubric, rubric_version, verdict,
                                          created_at_ms)
                 VALUES (1, 'script', 'check.sh', 'login', '1', 'passed', 5)"
            )
            .is_ok()
        );
        assert!(exec(&conn, "UPDATE evaluations SET verdict = 'failed'").is_err());

        let price =
            "INSERT INTO price_book (provider, model, token_class, usd_per_million, valid_from_ms,
                                             valid_to_ms, version)
                     VALUES ('openai', 'gpt-x', 'output', 10, ?1, ?2, 'v1')";
        assert!(conn.execute(price, params![100, 200]).is_ok());
        assert!(conn.execute(price, params![150, None::<i64>]).is_err());
        assert!(conn.execute(price, params![200, None::<i64>]).is_ok());
        // Closing the open range past the start of the next one would overlap too.
        assert!(
            exec(
                &conn,
                "UPDATE price_book SET valid_to_ms = 250 WHERE valid_from_ms = 100"
            )
            .is_err()
        );
        assert!(
            exec(
                &conn,
                "UPDATE price_book SET valid_to_ms = 300 WHERE valid_from_ms = 200"
            )
            .is_ok()
        );
    }

    #[test]
    fn usage_is_deduplicated_by_source_and_request() {
        let conn = db();
        seed(&conn);
        let insert = "INSERT INTO usage_requests (source, request_id, role, job, attempt, input_uncached,
                                                  cache_read, cache_write, output, reasoning, raw_usage_json,
                                                  received_at_ms)
                      VALUES (?1, 'resp_1', 'authoritative', 1, 1, 10, 5, 0, 7, ?2, '{}', 1)";
        assert!(conn.execute(insert, params!["codex_rollout", 3]).is_ok());
        assert!(conn.execute(insert, params!["codex_rollout", 3]).is_err());
        assert!(conn.execute(insert, params!["otel", 3]).is_ok());
        // Reasoning is part of output.
        assert!(
            conn.execute(
                "INSERT INTO usage_requests (source, request_id, role, input_uncached, cache_read,
                                             cache_write, output, reasoning, raw_usage_json, received_at_ms)
                 VALUES ('acp', 'r', 'authoritative', 0, 0, 0, 1, 2, '{}', 1)",
                []
            )
            .is_err()
        );
    }
}
