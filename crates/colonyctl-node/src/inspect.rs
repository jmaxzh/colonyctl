//! Looking at a node's data directory from outside the node program, for installing,
//! upgrading and uninstalling it (ADR 0025).
//!
//! Everything here opens `node.db` read-only: [`crate::db::open`] would migrate it, also
//! while another version's node program uses it.

use std::path::Path;
use std::time::Duration;

use colonyctl_platform::{AttemptMarker, ProcessIdentity, RecordedLaunch, RecordedTree};
use rusqlite::{Connection, OpenFlags};

use crate::NodeError;
use crate::db::{DB_FILE_NAME, DbError};

/// How long to wait for the running node program to let go of the database.
const BUSY_TIMEOUT: Duration = Duration::from_secs(5);

/// How long the processes of one attempt may take to end.
const KILL_TIMEOUT: Duration = Duration::from_secs(10);

/// Attempts recorded as not ended.
const OPEN: &str = "state IN ('launching', 'running', 'stopping')";

fn open(node_dir: &Path) -> Result<Option<Connection>, DbError> {
    let path = node_dir.join(DB_FILE_NAME);
    if !path.exists() {
        return Ok(None);
    }
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    conn.busy_timeout(BUSY_TIMEOUT)?;
    Ok(Some(conn))
}

/// How many attempts the node with the data directory `node_dir` has recorded as running.
/// They only do while its node program runs: after a crash the records stay until the next
/// start.
pub fn running_attempts(node_dir: &Path) -> Result<u32, NodeError> {
    let Some(conn) = open(node_dir)? else {
        return Ok(0);
    };
    let count = conn
        .query_row(
            &format!("SELECT count(*) FROM launches WHERE {OPEN}"),
            [],
            |r| r.get(0),
        )
        .map_err(DbError::from)?;
    Ok(count)
}

/// Ends the agents a node program that no longer runs left behind, as its next start would
/// (on Windows they ended with it). The records stay: the next start, if there is one, reports
/// the attempts as `lost`. Returns the jobs whose processes may still run.
///
/// The caller holds the node's lock.
pub async fn end_left_behind(node_dir: &Path) -> Result<Vec<u64>, NodeError> {
    let mut launches: Vec<(u64, RecordedLaunch)> = Vec::new();
    if let Some(conn) = open(node_dir)? {
        let read = |conn: &Connection| -> Result<Vec<(u64, RecordedLaunch)>, rusqlite::Error> {
            conn.prepare(&format!(
                "SELECT job, pid, process_start_time, boot_id, marker FROM launches WHERE {OPEN}"
            ))?
            .query_map([], |r| {
                let pid: Option<u32> = r.get(1)?;
                let start: Option<i64> = r.get(2)?;
                Ok((
                    u64::try_from(r.get::<_, i64>(0)?).unwrap_or(0),
                    RecordedLaunch {
                        root: pid.filter(|pid| *pid != 0).zip(start).map(|(pid, start)| {
                            ProcessIdentity {
                                pid,
                                start_time: u64::try_from(start).unwrap_or(0),
                            }
                        }),
                        boot_id: r.get(3)?,
                        marker: AttemptMarker::from_value(r.get::<_, String>(4)?),
                    },
                ))
            })?
            .collect()
        };
        launches = read(&conn).map_err(DbError::from)?;
    }
    if launches.is_empty() {
        return Ok(Vec::new());
    }
    let boot = colonyctl_platform::boot_id()?;
    let mut left = Vec::new();
    for (job, recorded) in launches {
        let tree = colonyctl_platform::kill_recorded_tree(&recorded, &boot, KILL_TIMEOUT).await;
        match tree {
            Ok(RecordedTree::Gone | RecordedTree::Killed) => {}
            Ok(_) => left.push(job),
            Err(e) => {
                tracing::warn!(job, error = %e, "cannot end what the job left behind");
                left.push(job);
            }
        }
    }
    Ok(left)
}

#[cfg(test)]
mod tests {
    use colonyctl_platform::ProcessTree;
    use rusqlite::params;

    use super::*;
    use crate::db;

    /// A command that waits for a minute.
    fn sleeper() -> tokio::process::Command {
        let mut command = if cfg!(windows) {
            let mut command = tokio::process::Command::new("ping");
            command.args(["-n", "60", "127.0.0.1"]);
            command
        } else {
            let mut command = tokio::process::Command::new("sleep");
            command.arg("60");
            command
        };
        command.stdout(std::process::Stdio::null());
        command
    }

    #[tokio::test]
    async fn running_attempts_are_counted_and_ended_without_changing_the_database() {
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(running_attempts(dir.path()).ok(), Some(0));
        assert!(!dir.path().join(DB_FILE_NAME).exists());

        // An older version's database, still open as in its running program.
        let marker = AttemptMarker::new("inspect-test", 7);
        let mut command = sleeper();
        marker.apply(&mut command);
        let mut tree = ProcessTree::spawn(command).unwrap_or_else(|e| panic!("{e}"));
        let conn =
            Connection::open(dir.path().join(DB_FILE_NAME)).unwrap_or_else(|e| panic!("{e}"));
        let written = || -> rusqlite::Result<()> {
            conn.pragma_update(None, "journal_mode", "WAL")?;
            conn.execute_batch(db::MIGRATIONS[0])?;
            conn.pragma_update(None, "user_version", 1)?;
            let boot = colonyctl_platform::boot_id().unwrap_or_default();
            let insert = "INSERT INTO launches (lease_epoch, job, attempt, task, runtime, state, boot_id, marker,
                                                pid, process_start_time, accepted_at_ms, ended_at_ms, outcome)
                          VALUES (?1, ?1, 1, 't', 'codex', ?2, ?3, ?4, ?5, ?6, 1, ?7, ?8)";
            let start = i64::try_from(tree.identity().start_time).unwrap_or(0);
            let none = None::<i64>;
            conn.execute(
                insert,
                params![
                    7,
                    "running",
                    boot,
                    marker.value(),
                    tree.pid(),
                    start,
                    none,
                    none
                ],
            )?;
            conn.execute(
                insert,
                params![8, "ended", boot, "other", none, none, 2, "completed"],
            )?;
            Ok(())
        };
        written().unwrap_or_else(|e| panic!("{e}"));

        assert_eq!(running_attempts(dir.path()).ok(), Some(1));
        let left = end_left_behind(dir.path()).await;
        assert_eq!(left.ok(), Some(Vec::new()));
        assert!(!tree.identity().is_running());
        let _ = tree.wait().await;
        assert_eq!(
            running_attempts(dir.path()).ok(),
            Some(1),
            "the record stays"
        );
        assert_eq!(db::schema_version(&conn).ok(), Some(1), "not migrated");
    }
}
