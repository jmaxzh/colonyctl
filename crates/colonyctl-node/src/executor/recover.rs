//! Recovery after a restart: attempts an earlier run left unfinished are ended and
//! reported `lost`, never run again.

use super::*;

/// How long the node waits for a recorded process tree to end after a restart.
const RECOVERY_KILL_TIMEOUT: Duration = Duration::from_secs(10);

impl Executor {
    /// Startup recovery: every attempt left in `launching`, `running` or `stopping` by an
    /// earlier run is ended (its recorded process tree killed, or found by its marker) and
    /// reported `lost`. Nothing is started again.
    pub async fn recover(&self) {
        let rows = match self.ctx.store.open_launches() {
            Ok(rows) => rows,
            Err(e) => {
                tracing::error!(error = %e, "cannot read launch records");
                return;
            }
        };
        let instance = self.ctx.store.instance_id().to_string();
        let boot = self.ctx.store.boot_id().as_str().to_owned();
        for row in rows {
            let recorded = RecordedLaunch {
                root: row
                    .pid
                    .filter(|pid| *pid != 0)
                    .zip(row.process_start_time)
                    .map(|(pid, start_time)| colonyctl_platform::ProcessIdentity {
                        pid,
                        start_time,
                    }),
                boot_id: row.boot_id.clone(),
                marker: AttemptMarker::new(&instance, row.lease_epoch),
            };
            let tree =
                colonyctl_platform::kill_recorded_tree(&recorded, &boot, RECOVERY_KILL_TIMEOUT)
                    .await;
            let tree_gone = matches!(tree, Ok(RecordedTree::Gone | RecordedTree::Killed));
            if let Err(e) = &tree {
                tracing::warn!(error = %e, epoch = row.lease_epoch, "a recorded process tree may still run");
            }
            if !tree_gone {
                self.lingering().insert(
                    row.lease_epoch,
                    Lingering {
                        job: JobId::new(row.job),
                        resources: row.resources.iter().map(ResourceName::new).collect(),
                        recorded: recorded.clone(),
                    },
                );
            }
            let ids = AttemptIds {
                job: JobId::new(row.job),
                attempt: AttemptNo::new(row.attempt),
                epoch: LeaseEpoch::new(row.lease_epoch),
            };
            let end = End {
                outcome: Outcome::Lost,
                verdict: None,
                exit: Some(ExitInfo {
                    code: None,
                    signal: None,
                    end: ProcessEnd::Unknown,
                }),
                stop_requested: row.stop_requested,
                duration_ms: None,
                error: Some(
                    "the node program stopped while the attempt was running; it is not run again"
                        .to_owned(),
                ),
                tree_gone,
                // Recovered after a restart: the node holds no quota of that time.
                quota_end: None,
            };
            self.commit_finished(ids, end, None, "lost").await;
        }
    }
}
