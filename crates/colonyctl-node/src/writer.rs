//! Batched commits of events to the outbox: up to
//! [`MAX_EVENTS_PER_BATCH`](colonyctl_protocol::node::limits::MAX_EVENTS_PER_BATCH)
//! events per transaction, or whatever arrived within [`BATCH_WINDOW`] of the first
//! (`docs/protocol.md` §6.1; spike S2 measured this on slow disks).
//!
//! Events whose commit must happen together with a state change (`job_accepted` with
//! `launching`, `job_finished` with the end of the launch record) are committed directly
//! through [`crate::store::Store::commit`] after a [`EventQueue::flush`], so that they
//! follow the attempt's earlier output in sequence order.
//!
//! Only event kinds the protocol version negotiated with the hub defines are committed
//! (`docs/protocol.md` §5.1): a kind of a later version is left out while the hub is
//! older. Events already in the outbox are sent as they were committed.

use std::sync::{Arc, PoisonError, RwLock};
use std::time::Duration;

use colonyctl_protocol::node::limits::MAX_EVENTS_PER_BATCH;
use colonyctl_protocol::node::{KnownEvent, NodeEvent, ProtocolVersion, RejectReason};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;

use crate::store::{NewEvent, Store};

/// How long the writer waits for more events after the first one before it commits.
pub(crate) const BATCH_WINDOW: Duration = Duration::from_millis(100);

/// How many queued events the writer buffers before senders wait.
const QUEUE_CAPACITY: usize = 4 * MAX_EVENTS_PER_BATCH;

enum Queued {
    Event(Box<NewEvent>),
    Flush(oneshot::Sender<()>),
}

/// The sending side of the writer. Cheap to clone.
#[derive(Debug, Clone)]
pub(crate) struct EventQueue {
    sender: mpsc::Sender<Queued>,
    /// The version negotiated on the latest connection; `None` before the first one.
    negotiated: Arc<RwLock<Option<ProtocolVersion>>>,
}

impl std::fmt::Debug for Queued {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Event(event) => f.debug_tuple("Event").field(&event.event.kind()).finish(),
            Self::Flush(_) => f.write_str("Flush"),
        }
    }
}

impl EventQueue {
    /// Starts the writer task on `store`. It ends when every queue clone is dropped,
    /// after committing what is queued.
    pub fn start(store: Arc<Store>) -> (Self, JoinHandle<()>) {
        let (sender, receiver) = mpsc::channel(QUEUE_CAPACITY);
        let task = tokio::spawn(run(store, receiver));
        let negotiated = Arc::new(RwLock::new(None));
        (Self { sender, negotiated }, task)
    }

    /// Records the version negotiated with the hub (`welcome.protocol`). It stays when
    /// the connection closes: the next hub is most likely the same one.
    pub fn set_negotiated(&self, version: ProtocolVersion) {
        *self
            .negotiated
            .write()
            .unwrap_or_else(PoisonError::into_inner) = Some(version);
    }

    /// Whether the version negotiated last defines the event's kind; before the first
    /// connection every kind counts as defined (a hub that does not know one stores it
    /// raw, protocol §6.4).
    pub fn hub_defines(&self, event: &NodeEvent) -> bool {
        let negotiated = *self
            .negotiated
            .read()
            .unwrap_or_else(PoisonError::into_inner);
        match (KnownEvent::version_of(event.kind()), negotiated) {
            (Some(needed), Some(version)) => needed <= version,
            _ => true,
        }
    }

    /// The reason of a `job_rejected` as the hub of the version negotiated last can handle
    /// it ([`RejectReason::narrowed`]).
    pub fn reason_for_hub(&self, reason: RejectReason) -> RejectReason {
        let negotiated = *self
            .negotiated
            .read()
            .unwrap_or_else(PoisonError::into_inner);
        negotiated.map_or(reason, |version| reason.narrowed(version))
    }

    /// Queues an event; waits while the queue is full. An event whose kind the
    /// negotiated version does not define is left out ([`EventQueue::hub_defines`]).
    /// Events queued after the writer stopped are lost (the node is shutting down).
    pub async fn push(&self, event: NewEvent) {
        if !self.hub_defines(&event.event) {
            tracing::debug!(
                kind = event.event.kind(),
                "the hub's protocol version does not define this event kind; not committed"
            );
            return;
        }
        if self
            .sender
            .send(Queued::Event(Box::new(event)))
            .await
            .is_err()
        {
            tracing::warn!("an event was queued after the outbox writer stopped");
        }
    }

    /// Commits everything queued before this call.
    pub async fn flush(&self) {
        let (done, wait) = oneshot::channel();
        if self.sender.send(Queued::Flush(done)).await.is_ok() {
            let _ = wait.await;
        }
    }
}

/// Appends `events`, retrying for as long as the failure is transient (a full disk, an
/// I/O error): lifecycle events are never dropped (protocol §6.3), and meanwhile the
/// queue fills up and holds back the sessions that produce events. Events that fail
/// for another reason would fail again and are dropped with an error.
async fn commit_with_retry(store: &Store, events: Vec<NewEvent>) {
    let count = events.len();
    let mut failures = 0u32;
    loop {
        match store.append(events.clone()) {
            Ok(_) => return,
            Err(e) if e.is_transient() => {
                tracing::error!(error = %e, count, failures, "cannot commit events to the outbox; retrying");
                tokio::time::sleep(crate::db::retry_delay(failures)).await;
                failures = failures.saturating_add(1);
            }
            Err(e) => {
                tracing::error!(error = %e, count, "cannot commit events to the outbox");
                return;
            }
        }
    }
}

async fn run(store: Arc<Store>, mut receiver: mpsc::Receiver<Queued>) {
    while let Some(first) = receiver.recv().await {
        let mut events = Vec::new();
        let mut flushes = Vec::new();
        match first {
            Queued::Event(event) => events.push(*event),
            Queued::Flush(done) => flushes.push(done),
        }
        let deadline = tokio::time::Instant::now() + BATCH_WINDOW;
        while flushes.is_empty() && events.len() < MAX_EVENTS_PER_BATCH {
            tokio::select! {
                next = receiver.recv() => match next {
                    Some(Queued::Event(event)) => events.push(*event),
                    Some(Queued::Flush(done)) => flushes.push(done),
                    None => break,
                },
                () = tokio::time::sleep_until(deadline) => break,
            }
        }
        if !events.is_empty() {
            commit_with_retry(&store, events).await;
        }
        for done in flushes {
            let _ = done.send(());
        }
    }
}

#[cfg(test)]
mod tests {
    use colonyctl_protocol::ids::BootId;
    use colonyctl_protocol::node::{KnownEvent, NoticeEvent, NoticeLevel};
    use colonyctl_runtimes::Redactor;

    use super::*;
    use crate::store::OutboxLimits;

    fn notice(i: usize) -> NewEvent {
        KnownEvent::Notice(NoticeEvent {
            level: NoticeLevel::Info,
            code: "n".into(),
            message: i.to_string(),
            job: None,
            attempt: None,
            lease_epoch: None,
            truncated: false,
        })
        .into()
    }

    fn store() -> Arc<Store> {
        let conn = crate::db::open_in_memory().unwrap_or_else(|e| panic!("{e}"));
        Arc::new(
            Store::open(
                conn,
                BootId::new("b"),
                Redactor::default(),
                OutboxLimits::default(),
            )
            .unwrap_or_else(|e| panic!("{e}")),
        )
    }

    #[tokio::test]
    async fn commits_in_batches_of_128() {
        let store = store();
        let (queue, task) = EventQueue::start(store.clone());
        for i in 0..300 {
            queue.push(notice(i)).await;
        }
        queue.flush().await;
        assert_eq!(store.stats().map(|s| s.pending_events).ok(), Some(300));
        assert_eq!(store.commits(), 3);
        drop(queue);
        assert!(task.await.is_ok());
    }

    fn usage_summary() -> NewEvent {
        KnownEvent::UsageSummary(colonyctl_protocol::node::UsageSummaryEvent {
            job: colonyctl_protocol::ids::JobId::new(1),
            attempt: colonyctl_protocol::ids::AttemptNo::FIRST,
            lease_epoch: colonyctl_protocol::ids::LeaseEpoch::new(1),
            source: colonyctl_protocol::usage::UsageSource::Otel,
            records: 0,
            dropped: 0,
        })
        .into()
    }

    /// Kinds of protocol 1.1 are committed before the first connection and with a hub of
    /// 1.1, not while the hub speaks 1.0; kinds of 1.0 always are.
    #[tokio::test]
    async fn kinds_the_hub_does_not_define_are_not_committed() {
        let store = store();
        let (queue, _task) = EventQueue::start(store.clone());
        let pending = |store: &Store| store.stats().map(|s| s.pending_events).unwrap_or(0);
        queue.push(usage_summary()).await;
        queue.flush().await;
        assert_eq!(pending(&store), 1, "before the first connection");
        queue.set_negotiated(ProtocolVersion::new(1, 0));
        queue.push(usage_summary()).await;
        queue.push(notice(1)).await;
        queue.flush().await;
        assert_eq!(pending(&store), 2, "only the notice with a hub of 1.0");
        queue.set_negotiated(ProtocolVersion::new(1, 1));
        queue.push(usage_summary()).await;
        queue.flush().await;
        assert_eq!(pending(&store), 3);
    }

    /// A hub of 1.1 would take `repo_unavailable` for a lasting reason.
    #[tokio::test]
    async fn reject_reasons_are_narrowed_for_an_older_hub() {
        let (queue, _task) = EventQueue::start(store());
        let reason = RejectReason::RepoUnavailable;
        assert_eq!(queue.reason_for_hub(reason), reason);
        queue.set_negotiated(ProtocolVersion::new(1, 1));
        assert_eq!(queue.reason_for_hub(reason), RejectReason::Capacity);
        queue.set_negotiated(ProtocolVersion::new(1, 2));
        assert_eq!(queue.reason_for_hub(reason), reason);
    }

    #[tokio::test]
    async fn a_single_event_is_committed_within_the_window() {
        let store = store();
        let (queue, _task) = EventQueue::start(store.clone());
        let started = tokio::time::Instant::now();
        queue.push(notice(1)).await;
        tokio::time::timeout(Duration::from_secs(5), store.committed().notified())
            .await
            .unwrap_or_else(|e| panic!("{e}"));
        assert!(started.elapsed() >= BATCH_WINDOW / 2);
        assert_eq!(store.commits(), 1);
    }

    /// A commit that fails because the database is busy (as on a full disk or an I/O
    /// error) is retried until it succeeds; nothing is dropped.
    #[tokio::test]
    async fn a_transient_failure_is_retried_until_the_commit_succeeds() {
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let path = dir.path().join(crate::db::DB_FILE_NAME);
        let conn = crate::db::open(&path).unwrap_or_else(|e| panic!("{e}"));
        conn.busy_timeout(Duration::from_millis(10))
            .unwrap_or_else(|e| panic!("{e}"));
        let store = Arc::new(
            Store::open(
                conn,
                BootId::new("b"),
                Redactor::default(),
                OutboxLimits::default(),
            )
            .unwrap_or_else(|e| panic!("{e}")),
        );
        let blocker = rusqlite::Connection::open(&path).unwrap_or_else(|e| panic!("{e}"));
        blocker
            .execute_batch("BEGIN EXCLUSIVE")
            .unwrap_or_else(|e| panic!("{e}"));
        let (queue, _task) = EventQueue::start(store.clone());
        for i in 0..3 {
            queue.push(notice(i)).await;
        }
        let flushed = tokio::spawn({
            let queue = queue.clone();
            async move { queue.flush().await }
        });
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert!(
            !flushed.is_finished(),
            "the commit cannot have succeeded yet"
        );
        blocker
            .execute_batch("COMMIT")
            .unwrap_or_else(|e| panic!("{e}"));
        tokio::time::timeout(Duration::from_secs(10), flushed)
            .await
            .unwrap_or_else(|e| panic!("{e}"))
            .unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(store.stats().map(|s| s.pending_events).ok(), Some(3));
    }
}
